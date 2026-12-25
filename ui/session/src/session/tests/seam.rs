//! The session's data accessors and mutations against the shadow backend.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{MISSION_LIVE, PR_248, THREAD_MAP_VIEW};
use akort_client::{AkortStore, StoreSnapshot};
use gpui::AppContext as _;

use crate::session::{DesktopSession, bootstrap_store, build_design_artifact_target};
use crate::v1;

#[gpui::test]
fn wave4_seam_hydrates_and_dispatches_against_shadow(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL, NODE_MAP_VIEW};
    use akort_client::{BackendMode, DeviceScope, connect};

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id.clone(),
            false,
            cx,
        )
    });
    // Waits for the store, then lets the session fold the outcome (and spawn any follow-up refresh).
    let settle = |cx: &mut gpui::TestAppContext,
                  what: &str,
                  cond: Box<dyn Fn(&StoreSnapshot) -> bool + Send + Sync>| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), store.wait_for(cond))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("store stream alive");
        });
        cx.run_until_parked();
    };
    let receipts = |s: &StoreSnapshot| s.receipts.len();

    session.read_with(cx, |s, _| {
        assert!(s.is_settled());
        assert!(s.account_sources().is_empty());
        assert!(s.import_manifests().is_empty());
        assert!(s.thread_read_grants().is_empty());
        assert!(s.plan_adoptions().is_empty());
        assert!(s.model_approval_policies().is_empty());
        assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Idle));
        assert!(!s.has_available_update() && !s.has_staged_update());
        assert!(s.pr_guide(PR_248).is_empty());
    });

    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: "src-seam".to_owned(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "claude".to_owned(),
        label: "Seam proxy".to_owned(),
        priority: 3,
        enabled: true,
        base_url: Some("https://proxy.example:8443".to_owned()),
        upstream_identity: "seam@example".to_owned(),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        secret_ref: Some("keychain:akort/account/claude/src-seam/api-key".to_owned()),
        generation: 1,
        ..Default::default()
    };
    let before = receipts(&store.snapshot());
    session.update(cx, |s, cx| {
        s.add_account_source(source, cx);
        s.create_thread_read_grant(
            THREAD_MAP_VIEW,
            AGENT_PR_WATCH,
            v1::ThreadReadGranteeKind::Agent,
            cx,
        );
    });
    settle(
        cx,
        "account source + grant receipts",
        Box::new(move |s| receipts(s) >= before + 2),
    );
    settle(
        cx,
        "account source + grant refreshes",
        Box::new(|s| {
            s.account_sources.contains_key("src-seam")
                && s.thread_read_grants
                    .values()
                    .any(|g| g.grantee_id == AGENT_PR_WATCH)
        }),
    );
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        let ids: Vec<&str> = s
            .account_sources_for_harness("claude")
            .into_iter()
            .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.as_str()))
            .collect();
        assert_eq!(ids, ["src-seam"]);
        assert!(s.account_source_status("src-seam").is_some());
        let grants = s.active_thread_read_grants(THREAD_MAP_VIEW);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].mission_id, mission_id);
        assert_eq!(s.thread_read_grants_for_grantee(AGENT_PR_WATCH).len(), 1);
    });

    let structural = session.read_with(cx, |s, _| {
        s.snapshot
            .plan_nodes
            .get(NODE_MAP_VIEW)
            .expect("map view node")
            .structural_revision
    });
    let before = receipts(&store.snapshot());
    session.update(cx, |s, cx| {
        s.waive_design(NODE_MAP_VIEW, structural, "owner accepts the map", cx)
    });
    settle(
        cx,
        "waiver receipt",
        Box::new(move |s| receipts(s) > before),
    );
    let waived = Some(v1::DesignGateState::Waived as i32);
    settle(
        cx,
        "waived gate refresh",
        Box::new(move |s| {
            s.design_gate(NODE_MAP_VIEW)
                .is_some_and(|g| g.state == waived)
        }),
    );
    let waiver_revision = session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        let gate = s.design_gate(NODE_MAP_VIEW).expect("cached gate");
        assert!(
            s.design_artifacts_for_node(NODE_MAP_VIEW).is_empty(),
            "a sourceless waiver carrier is never cached as an artifact"
        );
        let target =
            build_design_artifact_target(&s.snapshot, ENV_LOCAL, "mission-fallback", NODE_MAP_VIEW);
        assert_eq!(
            target.mission_id,
            gate.target.as_ref().and_then(|t| t.mission_id.clone())
        );
        assert_eq!(target.mission_id.as_deref(), Some(MISSION_LIVE));
        gate.artifact.as_ref().expect("waiver carrier").revision
    });

    let before = receipts(&store.snapshot());
    session.update(cx, |s, cx| {
        s.revoke_design_waiver(
            NODE_MAP_VIEW,
            structural,
            waiver_revision,
            "owner revokes the waiver",
            cx,
        )
    });
    settle(
        cx,
        "revocation receipt",
        Box::new(move |s| receipts(s) > before),
    );
    settle(
        cx,
        "revoked gate refresh",
        Box::new(move |s| {
            s.design_gate(NODE_MAP_VIEW)
                .is_some_and(|g| g.state != waived)
        }),
    );
    session.read_with(cx, |s, _| assert_eq!(s.last_error, None));

    let before = receipts(&store.snapshot());
    session.update(cx, |s, cx| s.check_for_update(None, cx));
    settle(
        cx,
        "update check receipt",
        Box::new(move |s| receipts(s) > before),
    );
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some("check for update: blocked"));
    });

    let before = receipts(&store.snapshot());
    session.update(cx, |s, cx| {
        s.adopt_agent("node-missing", AGENT_PR_WATCH, cx)
    });
    settle(cx, "adopt receipt", Box::new(move |s| receipts(s) > before));
    session.read_with(cx, |s, _| {
        assert_eq!(
            s.last_error.as_deref(),
            Some("adopt agent: target not found")
        );
        assert!(s.plan_adoption("node-missing").is_none());
    });

    store.close();
}

#[gpui::test]
fn remediation_seam_hydrates_pr_details_and_markers_against_shadow(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
    use akort_client::{BackendMode, DeviceScope, connect};

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let settle = |cx: &mut gpui::TestAppContext,
                  what: &str,
                  cond: Box<dyn Fn(&StoreSnapshot) -> bool + Send + Sync>| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), store.wait_for(cond))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("store stream alive");
        });
        cx.run_until_parked();
    };
    let drain = |cx: &mut gpui::TestAppContext| {
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    };

    session.read_with(cx, |s, _| {
        assert!(s.pr_checks(PR_248).is_empty());
        assert!(s.pr_threads(PR_248).is_empty());
        assert!(s.pr_changes(PR_248).is_empty());
        assert!(s.pr_hunks("change-248-map").is_empty());
        assert!(s.thread_markers(THREAD_COORDINATOR).is_empty());
    });

    session.update(cx, |s, cx| {
        s.refresh_pr_checks(PR_248, cx);
        s.refresh_pr_threads(PR_248, cx);
        s.refresh_pr_changes(PR_248, cx);
        s.refresh_pr_hunks("change-248-map", cx);
        s.refresh_markers(THREAD_COORDINATOR, cx);
    });
    settle(
        cx,
        "PR details and markers hydration",
        Box::new(|s| {
            !s.pr_checks(PR_248).is_empty()
                && !s.pr_threads(PR_248).is_empty()
                && !s.pr_changes(PR_248).is_empty()
                && !s.pr_hunks("change-248-map").is_empty()
                && !s.thread_markers(THREAD_COORDINATOR).is_empty()
        }),
    );
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(!s.pr_checks(PR_248).is_empty());
        assert!(!s.pr_threads(PR_248).is_empty());
        assert!(!s.pr_changes(PR_248).is_empty());
        assert!(!s.pr_hunks("change-248-map").is_empty());
        assert!(!s.thread_markers(THREAD_COORDINATOR).is_empty());
    });

    session.update(cx, |s, cx| {
        s.refresh_pr_checks_from(PR_248, "", cx);
        s.refresh_pr_threads_from(PR_248, "", cx);
        s.refresh_pr_changes_from(PR_248, "", cx);
        s.refresh_pr_hunks_from("change-248-map", "", cx);
        s.refresh_markers_from(THREAD_COORDINATOR, "", cx);
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(!s.pr_checks(PR_248).is_empty());
        assert!(!s.pr_threads(PR_248).is_empty());
        assert!(!s.pr_changes(PR_248).is_empty());
        assert!(!s.pr_hunks("change-248-map").is_empty());
        assert!(!s.thread_markers(THREAD_COORDINATOR).is_empty());
    });

    session.update(cx, |s, cx| s.refresh_pr_checks("", cx));
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("refresh PR checks:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    store.close();
}

#[gpui::test]
fn remediation_seam_routes_docs_upload_bridge_and_login_accessors(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
    use akort_client::{BackendMode, ClientError, DeviceScope, connect};

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id.clone(),
            false,
            cx,
        )
    });
    let drain = |cx: &mut gpui::TestAppContext| {
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    };

    // Direct Rpc<T> accessors validate client-side and route valid calls to the backend.
    let (
        bad_files,
        bad_search,
        bad_read,
        bad_upload,
        bad_mint,
        ok_index,
        ok_files,
        ok_search,
        ok_read,
        ok_stale,
        ok_upload,
        ok_mint,
    ) = session.read_with(cx, |s, _| {
        (
            s.docs_for_files("proj-1", vec![" ".into()]),
            s.docs_search("proj-1", " ", None, v1::PageRequest::default()),
            s.docs_read("proj-1", "", false, None),
            s.upload_artifact("invalid", "shot.png", vec![1], None, None),
            s.mint_bridge_token("bad:profile", Some(60)),
            s.docs_index("proj-1", None, v1::PageRequest::default()),
            s.docs_for_files("proj-1", vec!["src/lib.rs".into()]),
            s.docs_search(
                "proj-1",
                "atlas",
                Some(v1::DocKind::Domain),
                v1::PageRequest::default(),
            ),
            s.docs_read("proj-1", "doc-1", true, None),
            s.docs_list_stale("proj-1", v1::PageRequest::default()),
            s.upload_artifact(
                "image/png",
                "shot.png",
                vec![1, 2, 3],
                Some(THREAD_COORDINATOR.to_owned()),
                Some(mission_id.clone()),
            ),
            s.mint_bridge_token("profile-1", Some(60)),
        )
    });
    rt.block_on(async {
        assert!(matches!(
            bad_files.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            bad_search.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            bad_read.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            bad_upload.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            bad_mint.await,
            Err(ClientError::InvalidArgument(_))
        ));

        assert!(!matches!(
            ok_index.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_files.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_search.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_read.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_stale.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_upload.await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(!matches!(
            ok_mint.await,
            Err(ClientError::InvalidArgument(_))
        ));
    });

    // Receipt-dispatched mutations route errors cleanly and preserve drafts on failure.
    session.update(cx, |s, cx| {
        s.docs_upsert("proj-1", "../bad.md", b"hi".to_vec(), 0, cx)
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("upsert doc:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    session.update(cx, |s, cx| {
        s.docs_mark_verified("proj-1", "doc-1", "abc", cx)
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("verify doc:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    session.update(cx, |s, cx| s.docs_rebuild_index("proj-1", cx));
    drain(cx);

    session.update(cx, |s, cx| s.set_project_repo("proj-1", "", cx));
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("set project repo:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    session.update(cx, |s, cx| {
        s.send_with_attachments("", v1::Ref::default(), vec![], cx)
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("send with attachments:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    let invalid_attachment = v1::Ref {
        kind: "imports".to_owned(),
        id: "imp-1".to_owned(),
        ..Default::default()
    };
    session.update(cx, |s, cx| {
        s.set_thread_draft(THREAD_COORDINATOR, "keep draft".to_owned(), cx);
        s.send_message_with_attachments(
            THREAD_COORDINATOR,
            "keep draft",
            vec![invalid_attachment],
            cx,
        );
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("send with attachments:")),
            "unexpected error: {:?}",
            s.last_error
        );
        assert_eq!(s.thread_draft(THREAD_COORDINATOR), "keep draft");
    });

    session.update(cx, |s, cx| {
        s.launch_local_account_login("", "", None, None, cx)
    });
    drain(cx);
    session.read_with(cx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("launch local account login:")),
            "unexpected error: {:?}",
            s.last_error
        );
    });

    store.close();
}
