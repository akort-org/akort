use super::*;

#[tokio::test]
async fn canonical_target_resolution_blocks_mismatches_and_cross_scope() {
    let dir = TempDir::new("canonical-targets");
    let daemon = open_seeded(&dir);

    let (root_live, _) = auth_agent(
        &daemon,
        "tok-coord",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let (lead_map, _) = auth_agent(
        &daemon,
        "tok-lead-map",
        ids::AGENT_MAP_VIEW,
        "lead",
        ids::MISSION_LIVE,
    )
    .await;

    daemon
        .host(|tx| {
            tx.put(v1::Watcher {
                r#ref: Some(tx.make_ref("watchers", "watcher-search", 1)),
                rule_ref: Some(tx.make_ref("watch_rules", "rule-search-watcher", 1)),
                root_id: "agent-sr-1".into(),
                enabled: true,
                last_run_at: None,
                generation: 1,
            });
            tx.put(v1::ReviewThread {
                r#ref: Some(tx.make_ref("review_threads", "thread-92-1", 1)),
                pr_id: ids::PR_92.into(),
                quote: None,
                resolved: false,
                comment_count: 1,
                comments_ref: None,
            });
            tx.put(v1::LandingStage {
                r#ref: Some(tx.make_ref("landing_stages", "land-loc-0", 1)),
                lane_id: ids::NODE_LOCATION_STREAM.into(),
                repo_id: "atlas-app".into(),
                kind: Some(v1::LandingStageKind::Verify as i32),
                state: Some(v1::LandingStageState::Failed as i32),
                head_sha: "4e7a913".into(),
                receipt_ref: None,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed extra records");

    let bad_stop_subtree = daemon
        .submit(
            &lead_map,
            v1::StopSubtreeRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        entity_id: Some(ids::AGENT_ROUTE_REPLAY.into()),
                        ..live_target()
                    },
                    0,
                ),
                scope_ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: ids::AGENT_EVENTS.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("lead cannot smuggle sibling scope_ref on StopSubtree");
    assert_eq!(bad_stop_subtree.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>(ids::AGENT_EVENTS).and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );

    let cross_mission_stop_subtree = daemon
        .submit(
            &lead_map,
            v1::StopSubtreeRequest {
                meta: cmd_meta(&lead_map, live_target(), 0),
                scope_ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: "agent-sr-root".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("lead cannot StopSubtree across missions");
    assert_eq!(
        cross_mission_stop_subtree.code(),
        tonic::Code::PermissionDenied
    );

    let ok_stop_subtree = daemon
        .submit(
            &lead_map,
            v1::StopSubtreeRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        entity_id: Some(ids::AGENT_ROUTE_REPLAY.into()),
                        ..live_target()
                    },
                    0,
                ),
                scope_ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: ids::AGENT_ROUTE_REPLAY.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("lead may StopSubtree on own descendant");
    assert_eq!(
        ok_stop_subtree.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    let cross_mission_stop_all = daemon
        .submit(
            &root_live,
            v1::StopAllRequest {
                meta: cmd_meta(&root_live, live_target(), 0),
                scope_ref: Some(v1::Ref {
                    kind: "mission".into(),
                    id: ids::MISSION_SEARCH.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("root cannot StopAll another mission via scope_ref");
    assert_eq!(cross_mission_stop_all.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>("agent-sr-1").and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );

    let smuggled_pr_resolve = daemon
        .submit(
            &lead_map,
            v1::ResolveThreadRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        entity_id: Some(ids::PR_248.into()),
                        ..live_target()
                    },
                    0,
                ),
                thread_id: "thread-193-1".into(),
                resolved: true,
            },
        )
        .await
        .expect_err("lead cannot authorize own PR while resolving sibling thread_id");
    assert_eq!(smuggled_pr_resolve.code(), tonic::Code::PermissionDenied);

    let direct_sibling_thread = daemon
        .submit(
            &lead_map,
            v1::ResolveThreadRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        entity_id: Some("thread-193-1".into()),
                        ..live_target()
                    },
                    0,
                ),
                thread_id: "thread-193-1".into(),
                resolved: true,
            },
        )
        .await
        .expect_err("lead cannot resolve sibling PR thread addressed by thread_id");
    assert_eq!(direct_sibling_thread.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::ReviewThread>("thread-193-1")
            .map(|t| t.resolved)),
        Some(false)
    );

    let unlinked_pr_thread = daemon
        .submit(
            &root_live,
            v1::ResolveThreadRequest {
                meta: cmd_meta(
                    &root_live,
                    v1::Target {
                        entity_id: Some("thread-92-1".into()),
                        ..live_target()
                    },
                    0,
                ),
                thread_id: "thread-92-1".into(),
                resolved: true,
            },
        )
        .await
        .expect_err("root cannot mutate unlinked PR thread without mission scope");
    assert_eq!(unlinked_pr_thread.code(), tonic::Code::PermissionDenied);

    let own_thread_resolve = daemon
        .submit(
            &lead_map,
            v1::ResolveThreadRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        entity_id: Some("thread-248-1".into()),
                        ..live_target()
                    },
                    0,
                ),
                thread_id: "thread-248-1".into(),
                resolved: false,
            },
        )
        .await
        .expect("lead resolves thread on own subtree PR");
    assert_eq!(
        own_thread_resolve.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    let watcher_by_root = daemon
        .submit(
            &root_live,
            v1::SetWatcherRequest {
                meta: cmd_meta(
                    &root_live,
                    v1::Target {
                        entity_id: Some("agent-sr-1".into()),
                        ..live_target()
                    },
                    0,
                ),
                rule_ref: None,
                action: Some(v1::WatcherAction::Disable as i32),
            },
        )
        .await
        .expect_err("root cannot SetWatcher on another mission via root_id");
    assert_eq!(watcher_by_root.code(), tonic::Code::PermissionDenied);

    let watcher_by_rule = daemon
        .submit(
            &root_live,
            v1::SetWatcherRequest {
                meta: cmd_meta(&root_live, live_target(), 0),
                rule_ref: Some(v1::Ref {
                    kind: "watch_rules".into(),
                    id: "rule-search-watcher".into(),
                    ..Default::default()
                }),
                action: Some(v1::WatcherAction::Disable as i32),
            },
        )
        .await
        .expect_err("root cannot SetWatcher on another mission via rule_ref");
    assert_eq!(watcher_by_rule.code(), tonic::Code::PermissionDenied);

    let watcher_conflict = daemon
        .submit(
            &root_live,
            v1::SetWatcherRequest {
                meta: cmd_meta(
                    &root_live,
                    v1::Target {
                        entity_id: Some(ids::WATCHER_PRS.into()),
                        ..live_target()
                    },
                    0,
                ),
                rule_ref: Some(v1::Ref {
                    kind: "watch_rules".into(),
                    id: "rule-search-watcher".into(),
                    ..Default::default()
                }),
                action: Some(v1::WatcherAction::Disable as i32),
            },
        )
        .await
        .expect_err("root cannot SetWatcher with conflicting entity_id and rule_ref");
    assert_eq!(watcher_conflict.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Watcher>("watcher-search").map(|w| w.enabled)),
        Some(true)
    );

    let own_watcher_ok = daemon
        .submit(
            &root_live,
            v1::SetWatcherRequest {
                meta: cmd_meta(&root_live, live_target(), 0),
                rule_ref: Some(v1::Ref {
                    kind: "watch_rules".into(),
                    id: "rule-3-prs-every-30m".into(),
                    ..Default::default()
                }),
                action: Some(v1::WatcherAction::Disable as i32),
            },
        )
        .await
        .expect("root can SetWatcher in own mission via rule_ref");
    assert_eq!(
        own_watcher_ok.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    let bad_retry_landing = daemon
        .submit(
            &lead_map,
            v1::RetryLandingRequest {
                meta: cmd_meta(
                    &lead_map,
                    v1::Target {
                        node_id: Some(ids::NODE_MAP_VIEW.into()),
                        ..live_target()
                    },
                    0,
                ),
                stage_receipt: Some(v1::Ref {
                    kind: "landing_stages".into(),
                    id: "land-loc-0".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("lead cannot RetryLanding on sibling lane via stage_receipt");
    assert_eq!(bad_retry_landing.code(), tonic::Code::PermissionDenied);

    daemon.shutdown();
}
