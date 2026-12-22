use super::*;

#[tokio::test]
async fn completed_set_watcher_remove_remains_replayable_across_restart() {
    use akort_proto::v1::tree_service_server::TreeService;
    use tonic::metadata::MetadataValue;

    let dir = TempDir::new("watcher-remove-replay");
    let daemon = open_seeded(&dir);

    let (root_live, root_live_bearer) = auth_agent(
        &daemon,
        "tok-watch-root-live",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let (root_search, _) = auth_agent(
        &daemon,
        "tok-watch-root-search",
        "agent-sr-root",
        "coordinator",
        ids::MISSION_SEARCH,
    )
    .await;

    daemon
        .host(|tx| {
            tx.put(v1::Watcher {
                r#ref: Some(tx.make_ref("watchers", "watcher-live-rule", 1)),
                rule_ref: Some(tx.make_ref("watch_rules", "rule-live-custom", 1)),
                root_id: "agent-w001".into(),
                enabled: true,
                last_run_at: None,
                generation: 1,
            });
            tx.put(v1::Watcher {
                r#ref: Some(tx.make_ref("watchers", "watcher-search", 1)),
                rule_ref: Some(tx.make_ref("watch_rules", "rule-search-watcher", 1)),
                root_id: "agent-sr-1".into(),
                enabled: true,
                last_run_at: None,
                generation: 1,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed watchers");

    let remove_by_id = v1::SetWatcherRequest {
        meta: cmd_meta(
            &root_live,
            v1::Target {
                entity_id: Some(ids::WATCHER_PRS.into()),
                ..live_target()
            },
            0,
        ),
        rule_ref: None,
        action: Some(v1::WatcherAction::Remove as i32),
    };
    let removed_id_receipt = daemon
        .submit(&root_live, remove_by_id.clone())
        .await
        .expect("root removes own watcher by id");
    assert_eq!(
        removed_id_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    assert!(daemon.read(|s| s.get::<v1::Watcher>(ids::WATCHER_PRS).is_none()));
    assert_eq!(
        daemon.read(|s| s
            .internal
            .removed_watcher_missions
            .get(ids::WATCHER_PRS)
            .cloned()),
        Some(ids::MISSION_LIVE.to_owned())
    );

    let remove_by_rule = v1::SetWatcherRequest {
        meta: cmd_meta(&root_live, live_target(), 0),
        rule_ref: Some(v1::Ref {
            kind: "watch_rules".into(),
            id: "rule-live-custom".into(),
            ..Default::default()
        }),
        action: Some(v1::WatcherAction::Remove as i32),
    };
    let removed_rule_receipt = daemon
        .submit(&root_live, remove_by_rule.clone())
        .await
        .expect("root removes own watcher by rule_ref");
    assert_eq!(
        removed_rule_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    assert!(daemon.read(|s| s.get::<v1::Watcher>("watcher-live-rule").is_none()));

    assert_eq!(
        daemon
            .submit(&root_live, remove_by_id.clone())
            .await
            .expect("identical SetWatcher(Remove) by id replays before restart"),
        removed_id_receipt
    );
    assert_eq!(
        daemon
            .submit(&root_live, remove_by_rule.clone())
            .await
            .expect("identical SetWatcher(Remove) by rule_ref replays before restart"),
        removed_rule_receipt
    );

    assert_eq!(
        daemon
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
                    rule_ref: None,
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect_err("SetWatcher(Disable) on removed watcher stays denied")
            .code(),
        tonic::Code::PermissionDenied
    );

    let search_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_SEARCH.into()),
        ..Default::default()
    };
    let remove_search = v1::SetWatcherRequest {
        meta: cmd_meta(
            &root_search,
            v1::Target {
                entity_id: Some("watcher-search".into()),
                ..search_target.clone()
            },
            0,
        ),
        rule_ref: None,
        action: Some(v1::WatcherAction::Remove as i32),
    };
    let removed_search_receipt = daemon
        .submit(&root_search, remove_search.clone())
        .await
        .expect("search root removes own watcher");
    assert_eq!(
        removed_search_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    assert_eq!(
        daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(
                        &root_live,
                        v1::Target {
                            entity_id: Some("watcher-search".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    rule_ref: None,
                    action: Some(v1::WatcherAction::Remove as i32),
                },
            )
            .await
            .expect_err("root cannot remove foreign mission's deleted watcher by id")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(&root_live, live_target(), 0),
                    rule_ref: Some(v1::Ref {
                        kind: "watch_rules".into(),
                        id: "rule-search-watcher".into(),
                        ..Default::default()
                    }),
                    action: Some(v1::WatcherAction::Remove as i32),
                },
            )
            .await
            .expect_err("root cannot remove foreign mission's deleted watcher by rule_ref")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &root_search,
                v1::SetWatcherRequest {
                    meta: cmd_meta(
                        &root_search,
                        v1::Target {
                            entity_id: Some(ids::WATCHER_PRS.into()),
                            ..search_target
                        },
                        0,
                    ),
                    rule_ref: None,
                    action: Some(v1::WatcherAction::Remove as i32),
                },
            )
            .await
            .expect_err("foreign root cannot remove Mission Live's deleted watcher")
            .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
    let daemon = open_seeded(&dir);

    assert_eq!(
        daemon
            .submit(&root_live, remove_by_id.clone())
            .await
            .expect("SetWatcher(Remove) by id replays after restart"),
        removed_id_receipt
    );
    assert_eq!(
        daemon
            .submit(&root_live, remove_by_rule.clone())
            .await
            .expect("SetWatcher(Remove) by rule_ref replays after restart"),
        removed_rule_receipt
    );
    assert_eq!(
        daemon
            .submit(&root_search, remove_search)
            .await
            .expect("search root SetWatcher(Remove) replays after restart"),
        removed_search_receipt
    );

    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-watch-root-live'",
                    [],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoke root_live token");

    assert_eq!(
        daemon
            .submit(&root_live, remove_by_id.clone())
            .await
            .expect_err("revoked token retry of SetWatcher(Remove) rejected before replay")
            .code(),
        tonic::Code::PermissionDenied
    );

    let svc = crate::server::AkortService::new(daemon.clone());
    let mut req = tonic::Request::new(remove_by_id);
    req.metadata_mut().insert(
        crate::server::CREDENTIAL_HEADER,
        MetadataValue::try_from(root_live_bearer.as_str()).expect("meta"),
    );
    assert_eq!(
        svc.set_watcher(req)
            .await
            .expect_err("revoked bearer gRPC retry of SetWatcher(Remove) rejected")
            .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
}
