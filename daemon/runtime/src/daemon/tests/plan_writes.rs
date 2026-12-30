use super::*;

fn run_selection(nodes: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    for node in nodes {
        v1::NodeRevisionPrecondition {
            node_id: (*node).into(),
            expected_revision: 0,
        }
        .encode_length_delimited(&mut body)
        .expect("encode");
    }
    body
}

#[tokio::test]
async fn plan_writes_authorize_all_secondary_entities_inline_and_staged() {
    let dir = TempDir::new("plan-secondary-authz");
    let daemon = open_seeded(&dir);

    daemon
        .host(|tx| {
            plan_engine::add_node(
                tx,
                ids::MISSION_SEARCH,
                "atlas-api",
                v1::PlanNode {
                    id: "node-search-1".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: "agent-sr-1".into(),
                    ..Default::default()
                },
            )?;
            tx.internal()
                .nodes
                .entry("node-search-1".into())
                .or_default()
                .done = true;

            plan_engine::add_node(
                tx,
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "node-own-ready".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: ids::AGENT_ROUTE_REPLAY.into(),
                    ..Default::default()
                },
            )?;
            plan_engine::add_node(
                tx,
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "node-sibling-ready".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: ids::AGENT_EVENTS.into(),
                    ..Default::default()
                },
            )?;
            plan_engine::add_node(
                tx,
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "node-live-done".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: ids::AGENT_MAP_VIEW.into(),
                    ..Default::default()
                },
            )?;
            tx.internal()
                .nodes
                .entry("node-live-done".into())
                .or_default()
                .done = true;

            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-cross-source", 1)),
                lane_id: ids::NODE_MAP_VIEW.into(),
                source_lane_id: ids::NODE_LOCATION_STREAM.into(),
                review_id: "review-cross".into(),
                reviewed_sha: ids::HEAD_248.into(),
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Cross-subtree source lane".into(),
                state: Some(v1::FindingState::Open as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed plan nodes");

    let (root_live, _) = auth_agent(
        &daemon,
        "tok-root-plan",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let (lead_map, _) = auth_agent(
        &daemon,
        "tok-lead-plan",
        ids::AGENT_MAP_VIEW,
        "lead",
        ids::MISSION_LIVE,
    )
    .await;
    let (reviewer, _) = auth_agent(
        &daemon,
        "tok-rev-plan",
        ids::AGENT_ROUTE_REPLAY,
        "reviewer",
        ids::MISSION_LIVE,
    )
    .await;
    bind_reviewer(
        &daemon,
        ids::AGENT_ROUTE_REPLAY,
        ids::NODE_MAP_VIEW,
        ids::HEAD_248,
        "slot-rev-staged-ok",
    )
    .await;

    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::RunReadyRequest {
                    meta: cmd_meta(&lead_map, live_target(), 0),
                    selection_ref: None,
                },
            )
            .await
            .expect_err("lead cannot run unfiltered mission-wide RunReady")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::RunReadyRequest {
                    meta: cmd_meta(&lead_map, live_target(), 0),
                    selection_ref: Some(v1::Ref {
                        kind: "plan_nodes".into(),
                        id: "node-sibling-ready".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("lead cannot RunReady sibling lane inline")
            .code(),
        tonic::Code::PermissionDenied
    );

    let mixed_run_batch = stage_for_actor(
        &daemon,
        &lead_map,
        live_target(),
        v1::StagePurpose::RunSelection,
        run_selection(&["node-own-ready", "node-sibling-ready"]),
    )
    .await;
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::RunReadyRequest {
                    meta: cmd_meta(&lead_map, live_target(), 0),
                    selection_ref: Some(mixed_run_batch),
                },
            )
            .await
            .expect_err("lead cannot RunReady staged batch containing sibling lane")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert!(!daemon.read(|s| s.internal.nodes["node-own-ready"].running));
    assert!(!daemon.read(|s| s.internal.nodes["node-sibling-ready"].running));

    let own_run_batch = stage_for_actor(
        &daemon,
        &lead_map,
        live_target(),
        v1::StagePurpose::RunSelection,
        run_selection(&["node-own-ready"]),
    )
    .await;
    let ran_own = daemon
        .submit(
            &lead_map,
            v1::RunReadyRequest {
                meta: cmd_meta(&lead_map, live_target(), 0),
                selection_ref: Some(own_run_batch),
            },
        )
        .await
        .expect("lead RunReady own subtree staged batch succeeds");
    assert_eq!(ran_own.revision, 1);

    let search_rev = daemon.read(|s| s.get::<v1::PlanNode>("node-search-1").unwrap().revision);
    assert_eq!(
        daemon
            .submit(
                &root_live,
                v1::CompactPlanRequest {
                    meta: cmd_meta(
                        &root_live,
                        v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            ..Default::default()
                        },
                        0,
                    ),
                    milestone_id: "ms-cross-inline".into(),
                    selection: vec![v1::NodeRevisionPrecondition {
                        node_id: "node-search-1".into(),
                        expected_revision: search_rev,
                    }],
                    selection_ref: None,
                },
            )
            .await
            .expect_err("root cannot CompactPlan cross-mission node inline")
            .code(),
        tonic::Code::PermissionDenied
    );

    let mut cross_compact_bytes = Vec::new();
    v1::NodeRevisionPrecondition {
        node_id: "node-search-1".into(),
        expected_revision: search_rev,
    }
    .encode_length_delimited(&mut cross_compact_bytes)
    .expect("encode precondition");
    let compact_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        entity_id: Some("ms-cross-staged".into()),
        ..Default::default()
    };
    let cross_compact_ref = stage_for_actor(
        &daemon,
        &root_live,
        compact_target.clone(),
        v1::StagePurpose::PlanCompactSelection,
        cross_compact_bytes,
    )
    .await;
    assert_eq!(
        daemon
            .submit(
                &root_live,
                v1::CompactPlanRequest {
                    meta: cmd_meta(&root_live, compact_target, 0),
                    milestone_id: "ms-cross-staged".into(),
                    selection: vec![],
                    selection_ref: Some(cross_compact_ref),
                },
            )
            .await
            .expect_err("root cannot CompactPlan cross-mission node via staged batch")
            .code(),
        tonic::Code::PermissionDenied
    );

    let live_done_rev = daemon.read(|s| s.get::<v1::PlanNode>("node-live-done").unwrap().revision);
    let compact_own_req = v1::CompactPlanRequest {
        meta: cmd_meta(&root_live, live_target(), 0),
        milestone_id: "ms-live-own".into(),
        selection: vec![v1::NodeRevisionPrecondition {
            node_id: "node-live-done".into(),
            expected_revision: live_done_rev,
        }],
        selection_ref: None,
    };
    let compacted = daemon
        .submit(&root_live, compact_own_req.clone())
        .await
        .expect("root compacts own-mission node");
    assert_eq!(compacted.phase, Some(v1::ReceiptPhase::Completed as i32));
    let replayed_compact = daemon
        .submit(&root_live, compact_own_req)
        .await
        .expect("valid root replays own-mission compact receipt");
    assert_eq!(replayed_compact, compacted);

    let map_rev = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).unwrap().revision);
    let map_target = v1::Target {
        node_id: Some(ids::NODE_MAP_VIEW.into()),
        ..live_target()
    };
    assert_eq!(
        daemon
            .submit(
                &reviewer,
                v1::ReviewSubmitRequest {
                    meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                    reviewed_sha: ids::HEAD_248.into(),
                    review_slot_id: "slot-rev-inline".into(),
                    review_generation: 2,
                    review_round: 1,
                    verdict: Some(v1::ReviewVerdict {
                        verdict: Some(v1::Verdict::RequestChanges as i32),
                        blocking_findings: vec![v1::FindingInput {
                            severity: Some(v1::Severity::P1 as i32),
                            summary: "Cross-mission finding".into(),
                            affected_node_id: "node-search-1".into(),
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
            .expect_err("reviewer cannot attach inline finding on cross-mission affected_node")
            .code(),
        tonic::Code::PermissionDenied
    );

    let staged_bad_verdict = v1::ReviewVerdict {
        verdict: Some(v1::Verdict::RequestChanges as i32),
        blocking_findings: vec![],
        follow_ups: vec![v1::FollowUp {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            summary: "Staged cross-mission follow-up".into(),
            affected_node_id: "node-search-1".into(),
            evidence_ref: None,
            anchors: vec![],
            code_kind: None,
            silent_false_pass: false,
        }],
        batch_ref: None,
    }
    .encode_to_vec();
    let bad_verdict_ref = stage_for_actor(
        &daemon,
        &reviewer,
        map_target.clone(),
        v1::StagePurpose::ReviewVerdict,
        staged_bad_verdict,
    )
    .await;
    assert_eq!(
        daemon
            .submit(
                &reviewer,
                v1::ReviewSubmitRequest {
                    meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                    reviewed_sha: ids::HEAD_248.into(),
                    review_slot_id: "slot-rev-staged".into(),
                    review_generation: 2,
                    review_round: 1,
                    verdict: Some(v1::ReviewVerdict {
                        verdict: Some(v1::Verdict::RequestChanges as i32),
                        blocking_findings: vec![],
                        follow_ups: vec![],
                        batch_ref: Some(bad_verdict_ref),
                    }),
                },
            )
            .await
            .expect_err("reviewer cannot attach cross-mission finding via staged verdict batch")
            .code(),
        tonic::Code::PermissionDenied
    );

    let staged_ok_verdict = v1::ReviewVerdict {
        verdict: Some(v1::Verdict::RequestChanges as i32),
        blocking_findings: vec![],
        follow_ups: vec![v1::FollowUp {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            summary: "Staged same-mission follow-up".into(),
            affected_node_id: ids::NODE_MAP_VIEW.into(),
            evidence_ref: None,
            anchors: vec![],
            code_kind: None,
            silent_false_pass: false,
        }],
        batch_ref: None,
    }
    .encode_to_vec();
    let ok_verdict_ref = stage_for_actor(
        &daemon,
        &reviewer,
        map_target.clone(),
        v1::StagePurpose::ReviewVerdict,
        staged_ok_verdict,
    )
    .await;
    let ok_staged_review = daemon
        .submit(
            &reviewer,
            v1::ReviewSubmitRequest {
                meta: cmd_meta(&reviewer, map_target, map_rev),
                reviewed_sha: ids::HEAD_248.into(),
                review_slot_id: "slot-rev-staged-ok".into(),
                review_generation: 2,
                review_round: 1,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::RequestChanges as i32),
                    blocking_findings: vec![],
                    follow_ups: vec![],
                    batch_ref: Some(ok_verdict_ref),
                }),
            },
        )
        .await
        .expect("reviewer submits same-mission staged verdict batch");
    assert_eq!(
        ok_staged_review.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    let fu_rev = daemon.read(|s| {
        s.get::<v1::Finding>(ids::FOLLOW_UP_RECONNECT_TIMER)
            .and_then(|f| f.r#ref.as_ref().map(|r| r.revision))
            .unwrap()
    });
    let fu_target = v1::Target {
        entity_id: Some(ids::FOLLOW_UP_RECONNECT_TIMER.into()),
        ..live_target()
    };
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::TriageFindingRequest {
                    meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                    disposition: Some(v1::TriageDisposition::BoundLane as i32),
                    reason: None,
                    revisit_when: None,
                    assignee: None,
                    prerequisite: Some(v1::Ref {
                        kind: "plan_nodes".into(),
                        id: "node-sibling-ready".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("lead cannot bind prerequisite outside own subtree")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::TriageFindingRequest {
                    meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                    disposition: Some(v1::TriageDisposition::FixNow as i32),
                    reason: None,
                    revisit_when: None,
                    assignee: Some(ids::AGENT_EVENTS.into()),
                    prerequisite: None,
                },
            )
            .await
            .expect_err("lead cannot assign finding outside own subtree")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::TriageFindingRequest {
                    meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                    disposition: Some(v1::TriageDisposition::HotfixSpawned as i32),
                    reason: None,
                    revisit_when: None,
                    assignee: Some("agent-sr-1".into()),
                    prerequisite: None,
                },
            )
            .await
            .expect_err("lead cannot spawn hotfix assigned to cross-mission agent")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &lead_map,
                v1::TriageFindingRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some("finding-cross-source".into()),
                            ..live_target()
                        },
                        1,
                    ),
                    disposition: Some(v1::TriageDisposition::Deferred as i32),
                    reason: Some("later".into()),
                    revisit_when: Some("v2".into()),
                    assignee: None,
                    prerequisite: None,
                },
            )
            .await
            .expect_err("lead cannot triage finding whose source_lane is outside own subtree")
            .code(),
        tonic::Code::PermissionDenied
    );
    let ok_triage = daemon
        .submit(
            &lead_map,
            v1::TriageFindingRequest {
                meta: cmd_meta(&lead_map, fu_target, fu_rev),
                disposition: Some(v1::TriageDisposition::FixNow as i32),
                reason: None,
                revisit_when: None,
                assignee: Some(ids::AGENT_ROUTE_REPLAY.into()),
                prerequisite: None,
            },
        )
        .await
        .expect("lead triages own subtree finding to own descendant");
    assert_eq!(ok_triage.phase, Some(v1::ReceiptPhase::Completed as i32));

    daemon.shutdown();
}
