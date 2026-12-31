use super::*;

#[tokio::test]
async fn finding_evidence_ref_cannot_smuggle_or_grant_foreign_artifact_access() {
    use akort_rpc::v1::mission_service_server::MissionService;
    use tonic::metadata::MetadataValue;

    let dir = TempDir::new("artifact-ref-smuggling");
    let daemon = open_seeded(&dir);

    let (reviewer, reviewer_bearer) = auth_agent(
        &daemon,
        "tok-art-reviewer",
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
        "slot-legit-art",
    )
    .await;
    let (root_live, _) = auth_agent(
        &daemon,
        "tok-art-root-live",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let (worker, _) = auth_agent(
        &daemon,
        "tok-art-worker",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;

    daemon
        .host(|tx| {
            let put_art = |tx: &mut Tx, id: &str, author: &str| {
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", id, 1)),
                    author_id: author.into(),
                    media_type: "text/plain".into(),
                    ..Default::default()
                });
                tx.put(v1::Chunk {
                    r#ref: Some(tx.make_ref("chunks", &format!("{id}/0"), 1)),
                    ordinal: 0,
                    data: format!("secret:{id}").into_bytes(),
                    digest: format!("digest:{id}"),
                });
            };
            put_art(tx, "art-search-secret", "agent-sr-1");
            put_art(tx, "art-owner-unscoped", "owner");
            put_art(tx, "art-host-search-att", "host");
            put_art(tx, "art-live-agent", "agent-w001");
            put_art(tx, "art-owner-live-att", "owner");

            tx.internal().nodes.insert(
                "node-search-att".into(),
                crate::state::NodeMeta {
                    mission_id: ids::MISSION_SEARCH.into(),
                    repo_id: "atlas-search".into(),
                    attestation: Some(crate::state::Attestation {
                        artifact_ref: Some("art-host-search-att".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            if let Some(mut meta) = tx.internal().nodes.get_mut(ids::NODE_MAP_VIEW) {
                meta.attestation = Some(crate::state::Attestation {
                    artifact_ref: Some("art-owner-live-att".into()),
                    ..meta.attestation.clone().unwrap_or_default()
                });
            }
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", "stage-live-check", 1)),
                owner: Some(tx.make_ref("missions", ids::MISSION_LIVE, 1)),
                ordinal: 1,
                name: "LiveCheckStage".into(),
                ..Default::default()
            });
            tx.put(v1::StageCheck {
                r#ref: Some(tx.make_ref("stage_checks", "check-live-1", 1)),
                stage_id: "stage-live-check".into(),
                ordinal: 1,
                name: "Tests".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed artifacts");

    let map_rev = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).unwrap().revision);
    let map_target = v1::Target {
        node_id: Some(ids::NODE_MAP_VIEW.into()),
        ..live_target()
    };

    for bad_ref in [
        v1::Ref {
            kind: "artifacts".into(),
            id: "art-search-secret".into(),
            ..Default::default()
        },
        v1::Ref {
            kind: "evidence".into(),
            id: "art-search-secret".into(),
            ..Default::default()
        },
        v1::Ref {
            kind: "chunks".into(),
            id: "art-search-secret/0".into(),
            ..Default::default()
        },
        v1::Ref {
            kind: "artifacts".into(),
            id: "art-owner-unscoped".into(),
            ..Default::default()
        },
        v1::Ref {
            kind: "artifacts".into(),
            id: "art-host-search-att".into(),
            ..Default::default()
        },
    ] {
        assert_eq!(
            daemon
                .submit(
                    &reviewer,
                    v1::ReviewSubmitRequest {
                        meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                        reviewed_sha: ids::HEAD_248.into(),
                        review_slot_id: "slot-smuggle-inline".into(),
                        review_generation: 2,
                        review_round: 1,
                        verdict: Some(v1::ReviewVerdict {
                            verdict: Some(v1::Verdict::RequestChanges as i32),
                            blocking_findings: vec![v1::FindingInput {
                                severity: Some(v1::Severity::P1 as i32),
                                summary: "Smuggled evidence".into(),
                                affected_node_id: ids::NODE_MAP_VIEW.into(),
                                evidence_ref: Some(bad_ref.clone()),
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
                .expect_err("ReviewSubmit inline foreign evidence_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );

        let finding_rev = daemon.read(|s| {
            s.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST)
                .and_then(|f| f.r#ref.as_ref())
                .map(|r| r.revision)
                .unwrap()
        });
        assert_eq!(
            daemon
                .submit(
                    &reviewer,
                    v1::UpdateFindingRequest {
                        meta: cmd_meta(
                            &reviewer,
                            v1::Target {
                                entity_id: Some(ids::FOLLOW_UP_REPLAY_TEST.into()),
                                ..live_target()
                            },
                            finding_rev,
                        ),
                        state: Some(v1::FindingState::Open as i32),
                        evidence_ref: Some(bad_ref.clone()),
                    },
                )
                .await
                .expect_err("UpdateFinding foreign evidence_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );
    }

    let staged_smuggle = v1::ReviewVerdict {
        verdict: Some(v1::Verdict::RequestChanges as i32),
        blocking_findings: vec![],
        follow_ups: vec![v1::FollowUp {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            summary: "Staged foreign artifact ref".into(),
            affected_node_id: ids::NODE_MAP_VIEW.into(),
            evidence_ref: Some(v1::Ref {
                kind: "artifacts".into(),
                id: "art-search-secret".into(),
                ..Default::default()
            }),
            anchors: vec![],
            code_kind: None,
            silent_false_pass: false,
        }],
        batch_ref: None,
    }
    .encode_to_vec();
    let smuggle_batch_ref = stage_for_actor(
        &daemon,
        &reviewer,
        map_target.clone(),
        v1::StagePurpose::ReviewVerdict,
        staged_smuggle,
    )
    .await;
    assert_eq!(
        daemon
            .submit(
                &reviewer,
                v1::ReviewSubmitRequest {
                    meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                    reviewed_sha: ids::HEAD_248.into(),
                    review_slot_id: "slot-smuggle-staged".into(),
                    review_generation: 2,
                    review_round: 1,
                    verdict: Some(v1::ReviewVerdict {
                        verdict: Some(v1::Verdict::RequestChanges as i32),
                        blocking_findings: vec![],
                        follow_ups: vec![],
                        batch_ref: Some(smuggle_batch_ref),
                    }),
                },
            )
            .await
            .expect_err("ReviewSubmit staged foreign evidence_ref must be denied")
            .code(),
        tonic::Code::PermissionDenied
    );

    let foreign_ref = v1::Ref {
        kind: "artifacts".into(),
        id: "art-search-secret".into(),
        ..Default::default()
    };
    assert_eq!(
        daemon
            .submit(
                &root_live,
                v1::PublishContractRequest {
                    meta: cmd_meta(&root_live, map_target.clone(), 0),
                    signature_ref: Some(foreign_ref.clone()),
                    name: "LeakedContract".into(),
                    expected_version: 0,
                },
            )
            .await
            .expect_err("PublishContract foreign signature_ref must be denied")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &worker,
                v1::UpdateStageRequest {
                    meta: cmd_meta(&worker, live_target(), 0),
                    check_id: "check-live-1".into(),
                    evidence_ref: Some(foreign_ref.clone()),
                    waive_reason: None,
                },
            )
            .await
            .expect_err("UpdateStage foreign evidence_ref must be denied")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &worker,
                v1::AskParentRequest {
                    meta: cmd_meta(
                        &worker,
                        v1::Target {
                            entity_id: Some("agent-w001".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    context_ref: Some(foreign_ref),
                    ..Default::default()
                },
            )
            .await
            .expect_err("AskParent foreign context_ref must be denied")
            .code(),
        tonic::Code::PermissionDenied
    );

    let ok_review = daemon
        .submit(
            &reviewer,
            v1::ReviewSubmitRequest {
                meta: cmd_meta(&reviewer, map_target, map_rev),
                reviewed_sha: ids::HEAD_248.into(),
                review_slot_id: "slot-legit-art".into(),
                review_generation: 2,
                review_round: 1,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::RequestChanges as i32),
                    blocking_findings: vec![v1::FindingInput {
                        severity: Some(v1::Severity::P1 as i32),
                        summary: "Legit own-mission evidence".into(),
                        affected_node_id: ids::NODE_MAP_VIEW.into(),
                        evidence_ref: Some(v1::Ref {
                            kind: "artifacts".into(),
                            id: "art-live-agent".into(),
                            ..Default::default()
                        }),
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
        .expect("ReviewSubmit with own-mission artifact succeeds");
    assert_eq!(ok_review.phase, Some(v1::ReceiptPhase::Completed as i32));

    let finding_rev = daemon.read(|s| {
        s.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST)
            .and_then(|f| f.r#ref.as_ref())
            .map(|r| r.revision)
            .unwrap()
    });
    let ok_update = daemon
        .submit(
            &reviewer,
            v1::UpdateFindingRequest {
                meta: cmd_meta(
                    &reviewer,
                    v1::Target {
                        entity_id: Some(ids::FOLLOW_UP_REPLAY_TEST.into()),
                        ..live_target()
                    },
                    finding_rev,
                ),
                state: Some(v1::FindingState::Open as i32),
                evidence_ref: Some(v1::Ref {
                    kind: "artifacts".into(),
                    id: "art-owner-live-att".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("UpdateFinding with trusted mission-linked artifact succeeds");
    assert_eq!(ok_update.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Even if a persisted finding already carries a foreign or unscoped evidence_ref, reads still deny it.
    daemon
        .host(|tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-preexisting-foreign", 1)),
                lane_id: ids::NODE_MAP_VIEW.into(),
                summary: "Preexisting foreign ref".into(),
                evidence_ref: Some(tx.make_ref("artifacts", "art-search-secret", 1)),
                state: Some(v1::FindingState::Open as i32),
                ..Default::default()
            });
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-preexisting-owner", 1)),
                lane_id: ids::NODE_MAP_VIEW.into(),
                summary: "Preexisting unscoped owner ref".into(),
                evidence_ref: Some(tx.make_ref("artifacts", "art-owner-unscoped", 1)),
                state: Some(v1::FindingState::Open as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed findings with foreign evidence_ref");

    let svc = crate::server::AkortService::new(daemon.clone());
    fn with_bearer<T>(req_body: T, bearer: &str) -> tonic::Request<T> {
        let mut req = tonic::Request::new(req_body);
        req.metadata_mut().insert(
            crate::server::CREDENTIAL_HEADER,
            MetadataValue::try_from(bearer).expect("meta"),
        );
        req
    }

    let listed = svc
        .list_artifacts(with_bearer(
            v1::ListArtifactsRequest::default(),
            &reviewer_bearer,
        ))
        .await
        .expect("list_artifacts")
        .into_inner()
        .rows;
    let mut art_ids: Vec<String> = listed
        .iter()
        .map(|a| crate::state::ref_id(&a.r#ref))
        .collect();
    art_ids.sort();
    assert_eq!(art_ids, vec!["art-live-agent", "art-owner-live-att"]);

    for denied_id in [
        "art-search-secret",
        "art-owner-unscoped",
        "art-host-search-att",
    ] {
        assert_eq!(
            svc.list_artifacts(with_bearer(
                v1::ListArtifactsRequest {
                    window: Some(v1::Window {
                        target: Some(v1::Target {
                            entity_id: Some(denied_id.into()),
                            ..live_target()
                        }),
                        ..Default::default()
                    }),
                },
                &reviewer_bearer,
            ))
            .await
            .expect_err("direct ListArtifacts on foreign/unscoped finding ref denied")
            .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            svc.list_chunks(with_bearer(
                v1::ListChunksRequest {
                    window: None,
                    source: Some(v1::Ref {
                        kind: "artifacts".into(),
                        id: denied_id.into(),
                        ..Default::default()
                    }),
                },
                &reviewer_bearer,
            ))
            .await
            .expect_err("direct ListChunks on foreign/unscoped finding ref denied")
            .code(),
            tonic::Code::PermissionDenied
        );
    }

    let chunks = svc
        .list_chunks(with_bearer(
            v1::ListChunksRequest::default(),
            &reviewer_bearer,
        ))
        .await
        .expect("list_chunks")
        .into_inner()
        .rows;
    let mut chunk_ids: Vec<String> = chunks
        .iter()
        .map(|c| crate::state::ref_id(&c.r#ref))
        .collect();
    chunk_ids.sort();
    assert_eq!(chunk_ids, vec!["art-live-agent/0", "art-owner-live-att/0"]);

    daemon.shutdown();
}
