use super::*;

#[tokio::test]
async fn fail_closed_reads_filter_leases_waiters_artifacts_and_chunks() {
    use akort_rpc::v1::environment_service_server::EnvironmentService;
    use akort_rpc::v1::mission_service_server::MissionService;
    use tonic::metadata::MetadataValue;

    let dir = TempDir::new("fail-closed-reads");
    let daemon = open_seeded(&dir);

    let (_worker, worker_bearer) = auth_agent(
        &daemon,
        "tok-read-w1",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;
    // Spec 07: lead holds no lease_manage; fanout is the subtree-scoped role that does.
    daemon
        .host(|tx| {
            let mut agent = tx
                .get::<v1::Agent>(ids::AGENT_MAP_VIEW)
                .cloned()
                .expect("map view");
            agent.role_key = "fanout".into();
            tx.put(agent);
            let mut replay = tx
                .get::<v1::Agent>(ids::AGENT_ROUTE_REPLAY)
                .cloned()
                .expect("route replay");
            replay.state = Some(v1::AgentState::Waiting as i32);
            tx.put(replay);
            // A linked host's dispatch may hold a lease, yet names no agent or lane of this daemon.
            for dispatch in ["dispatch-lease", "dispatch-waiter"] {
                tx.sql()
                    .execute(
                        "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
                         VALUES (?1, 'r', 't', 's', 'env-b', 0, 'running', 0)",
                        [dispatch],
                    )
                    .map_err(|_| crate::error::unsupported())?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("make map view a fanout and seed live holders");
    let (_fanout, fanout_bearer) = auth_agent(
        &daemon,
        "tok-read-fanout",
        ids::AGENT_MAP_VIEW,
        "fanout",
        ids::MISSION_LIVE,
    )
    .await;

    let owner = Actor::owner();
    for (resource, holder) in [
        ("compile", "agent-w001"),
        ("compile", ids::AGENT_MAP_VIEW),
        ("compile", ids::AGENT_EVENTS),
        ("compile", "agent-sr-1"),
        ("compile", "dispatch-lease"),
        ("gpu", ids::AGENT_ROUTE_REPLAY),
        ("gpu", "dispatch-waiter"),
        ("gpu", "agent-w001"),
    ] {
        let r = daemon
            .submit(
                &owner,
                v1::AcquireLeaseRequest {
                    meta: cmd_meta(&owner, live_target(), 0),
                    resource_key: resource.into(),
                    holder_id: holder.into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect("acquire lease/waiter");
        assert!(matches!(
            r.phase.and_then(|p| v1::ReceiptPhase::try_from(p).ok()),
            Some(v1::ReceiptPhase::Completed | v1::ReceiptPhase::Accepted)
        ));
    }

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
                    data: format!("body:{id}").into_bytes(),
                    digest: format!("digest:{id}"),
                });
            };
            put_art(tx, "art-empty", "");
            put_art(tx, "art-owner-unscoped", "owner");
            put_art(tx, "art-host-unscoped", "host");
            put_art(tx, "art-owner-live-linked", "owner");
            put_art(tx, "art-owner-finding-only", "owner");
            put_art(tx, "art-host-contract-only", "host");
            put_art(tx, "art-host-check-only", "host");
            put_art(tx, "art-host-search-linked", "host");
            put_art(tx, "art-live-agent", "agent-w001");
            put_art(tx, "art-search-agent", "agent-sr-1");

            if let Some(mut meta) = tx.internal().nodes.get_mut(ids::NODE_MAP_VIEW) {
                meta.attestation = Some(crate::state::Attestation {
                    artifact_ref: Some("art-owner-live-linked".into()),
                    ..meta.attestation.clone().unwrap_or_default()
                });
            }
            if let Some(mut finding) = tx.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST).cloned() {
                finding.evidence_ref = Some(tx.make_ref("artifacts", "art-owner-finding-only", 1));
                tx.put(finding);
            }
            tx.put(v1::Contract {
                r#ref: Some(tx.make_ref("contracts", "contract-live-1", 1)),
                mission_id: ids::MISSION_LIVE.into(),
                name: "LiveContract".into(),
                version: 1,
                signature_ref: Some(tx.make_ref("artifacts", "art-host-contract-only", 1)),
                ..Default::default()
            });
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", "stage-live-art-test", 1)),
                owner: Some(tx.make_ref("missions", ids::MISSION_LIVE, 1)),
                ordinal: 99,
                name: "LiveStage".into(),
                ..Default::default()
            });
            tx.put(v1::StageCheck {
                r#ref: Some(tx.make_ref("stage_checks", "check-live-art-test", 1)),
                stage_id: "stage-live-art-test".into(),
                ordinal: 1,
                name: "Check".into(),
                evidence_ref: Some(tx.make_ref("artifacts", "art-host-check-only", 1)),
                ..Default::default()
            });
            tx.put(v1::Handoff {
                r#ref: Some(tx.make_ref("handoffs", "handoff-search-1", 1)),
                mission_id: ids::MISSION_SEARCH.into(),
                checkpoint_ref: Some(tx.make_ref("artifacts", "art-host-search-linked", 1)),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed artifacts");

    let svc = crate::server::AkortService::new(daemon.clone());
    fn with_bearer<T>(req_body: T, bearer: &str) -> tonic::Request<T> {
        let mut req = tonic::Request::new(req_body);
        req.metadata_mut().insert(
            crate::server::CREDENTIAL_HEADER,
            MetadataValue::try_from(bearer).expect("meta"),
        );
        req
    }

    let worker_leases = svc
        .list_leases(with_bearer(
            v1::ListLeasesRequest::default(),
            &worker_bearer,
        ))
        .await
        .expect("worker list_leases")
        .into_inner()
        .rows;
    let worker_lease_holders: Vec<&str> =
        worker_leases.iter().map(|l| l.holder_id.as_str()).collect();
    assert_eq!(worker_lease_holders, vec!["agent-w001"]);

    let worker_waiters = svc
        .list_waiters(with_bearer(
            v1::ListWaitersRequest::default(),
            &worker_bearer,
        ))
        .await
        .expect("worker list_waiters")
        .into_inner()
        .rows;
    let worker_waiter_holders: Vec<&str> = worker_waiters
        .iter()
        .map(|w| w.holder_id.as_str())
        .collect();
    assert_eq!(worker_waiter_holders, vec!["agent-w001"]);

    let fanout_leases = svc
        .list_leases(with_bearer(
            v1::ListLeasesRequest::default(),
            &fanout_bearer,
        ))
        .await
        .expect("fanout list_leases")
        .into_inner()
        .rows;
    let mut fanout_lease_holders: Vec<&str> =
        fanout_leases.iter().map(|l| l.holder_id.as_str()).collect();
    fanout_lease_holders.sort();
    assert_eq!(
        fanout_lease_holders,
        vec![ids::AGENT_MAP_VIEW, ids::AGENT_ROUTE_REPLAY]
    );

    let fanout_waiters = svc
        .list_waiters(with_bearer(
            v1::ListWaitersRequest::default(),
            &fanout_bearer,
        ))
        .await
        .expect("fanout list_waiters")
        .into_inner()
        .rows;
    assert!(
        fanout_waiters.is_empty(),
        "fanout must not see sibling, cross-mission, or unresolvable waiters: {fanout_waiters:?}"
    );

    let worker_artifacts = svc
        .list_artifacts(with_bearer(
            v1::ListArtifactsRequest::default(),
            &worker_bearer,
        ))
        .await
        .expect("worker list_artifacts")
        .into_inner()
        .rows;
    let mut art_ids: Vec<String> = worker_artifacts
        .iter()
        .map(|a| crate::state::ref_id(&a.r#ref))
        .collect();
    art_ids.sort();
    assert_eq!(art_ids, vec!["art-live-agent", "art-owner-live-linked"]);

    let worker_chunks = svc
        .list_chunks(with_bearer(
            v1::ListChunksRequest::default(),
            &worker_bearer,
        ))
        .await
        .expect("worker list_chunks")
        .into_inner()
        .rows;
    let mut chunk_ids: Vec<String> = worker_chunks
        .iter()
        .map(|c| crate::state::ref_id(&c.r#ref))
        .collect();
    chunk_ids.sort();
    assert_eq!(
        chunk_ids,
        vec!["art-live-agent/0", "art-owner-live-linked/0"]
    );

    assert_eq!(
        svc.list_chunks(with_bearer(
            v1::ListChunksRequest {
                window: None,
                source: Some(v1::Ref {
                    kind: "artifacts".into(),
                    id: "art-owner-unscoped".into(),
                    ..Default::default()
                }),
            },
            &worker_bearer,
        ))
        .await
        .expect_err("direct chunk read on unscoped owner artifact denied")
        .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
}

#[test]
fn canonical_browser_read_scope_binds_one_node_selector() {
    let mut agreeing = v1::Target {
        mission_id: Some(String::new()),
        node_id: Some(ids::NODE_MAP_VIEW.into()),
        ..Default::default()
    };
    assert_eq!(
        canonical_browser_read_scope(&mut agreeing).expect("node_id only"),
        ReadScope::Browser {
            mission_id: None,
            node_id: Some(ids::NODE_MAP_VIEW.into()),
        }
    );
    assert_eq!(agreeing.entity_id.as_deref(), Some(ids::NODE_MAP_VIEW));
    let mut conflicting = v1::Target {
        node_id: Some(ids::NODE_MAP_VIEW.into()),
        entity_id: Some(ids::NODE_ROUTE_REPLAY.into()),
        ..Default::default()
    };
    assert_eq!(
        canonical_browser_read_scope(&mut conflicting)
            .expect_err("node_id vs entity_id")
            .code(),
        tonic::Code::InvalidArgument
    );
}

#[tokio::test]
async fn wave4_reads_bind_scope_to_the_normalized_selector() {
    let dir = TempDir::new("wave4-read-selectors");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let (agent, _) = auth_agent(
        &daemon,
        "tok-wave4-selectors",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let gate_target = |mission: &str, node: Option<&str>, entity: Option<&str>| v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(mission.into()),
        node_id: node.map(Into::into),
        entity_id: entity.map(Into::into),
        ..Default::default()
    };

    for actor in [&owner, &agent] {
        let disagree = gate_target(
            ids::MISSION_LIVE,
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_ROUTE_REPLAY),
        );
        assert_eq!(
            daemon
                .read_design_gate(actor, disagree)
                .await
                .expect_err("design gate node_id vs entity_id")
                .code(),
            tonic::Code::InvalidArgument
        );
        let grants = v1::ListThreadReadGrantsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(ids::THREAD_COORDINATOR.into()),
                    entity_id: Some(ids::THREAD_MAP_VIEW.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        assert_eq!(
            daemon
                .read_thread_read_grants(actor, grants)
                .await
                .expect_err("grants thread_id vs entity_id")
                .code(),
            tonic::Code::InvalidArgument
        );
        let tabs = v1::ListTabBindingsRequest {
            window: Some(v1::Window {
                target: Some(gate_target(
                    ids::MISSION_LIVE,
                    Some(ids::NODE_MAP_VIEW),
                    Some(ids::NODE_ROUTE_REPLAY),
                )),
                ..Default::default()
            }),
        };
        assert_eq!(
            daemon
                .read_tab_bindings(actor, tabs)
                .await
                .expect_err("tab bindings node_id vs entity_id")
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    let foreign_mission = gate_target(ids::MISSION_SEARCH, None, Some(ids::NODE_MAP_VIEW));
    assert_eq!(
        daemon
            .read_design_gate(&agent, foreign_mission.clone())
            .await
            .expect_err("agent cannot authorize a foreign mission")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .read_design_gate(&owner, foreign_mission)
            .await
            .expect_err("node outside the named mission")
            .code(),
        tonic::Code::FailedPrecondition,
        "get_design_gate rejects a node outside target.mission_id as Rejected(NotFound)"
    );
    assert_eq!(
        daemon
            .read_design_gate(
                &agent,
                gate_target(ids::MISSION_LIVE, Some(ids::NODE_MAP_VIEW), None)
            )
            .await
            .expect_err("node_id-only selector is refused like get_design_gate")
            .code(),
        tonic::Code::InvalidArgument
    );
    let canonical = gate_target(
        ids::MISSION_LIVE,
        Some(ids::NODE_MAP_VIEW),
        Some(ids::NODE_MAP_VIEW),
    );
    let gate = daemon
        .read_design_gate(&agent, canonical)
        .await
        .expect("agreeing selector reads the same node it authorized");
    let resolved = gate.target.expect("gate target");
    assert_eq!(resolved.node_id.as_deref(), Some(ids::NODE_MAP_VIEW));
    assert_eq!(resolved.entity_id.as_deref(), Some(ids::NODE_MAP_VIEW));

    daemon.shutdown();
}
