//! Toasts, staged handoffs and session mutations against the shadow backend.

use std::sync::Arc;
use std::time::Duration;

use akort_client::AkortStore;
use akort_client::shadow::atlas::{AGENT_MAP_VIEW, PR_248};
use gpui::AppContext as _;

use crate::session::{
    DesktopSession, EnvTab, HandoffContextMode, HandoffTiming, ManagementView, PanelTab,
    RemoteConnectMode, StagedHandoff, ToastKind, bootstrap_store,
};
use crate::v1;

#[gpui::test]
fn wave2_view_stems_toasts_and_staged_handoff_lifecycle(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{
        ACCOUNT_CLAUDE_MAX, AGENT_PR_WATCH, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS,
        POOL_CLAUDE,
    };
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

    session.update(cx, |s, cx| {
        s.apply_initial_view("w2-new-thread-popover").unwrap();
        assert!(s.new_thread_popover_open);
        assert!(!s.dev_mode);

        s.apply_initial_view("w2-context-handoff").unwrap();
        assert!(s.route_picker_open);
        assert_eq!(s.route_picker_target_agent.as_deref(), Some(AGENT_MAP_VIEW));
        assert_eq!(
            s.inline_agent.as_ref().map(|t| t.agent_id.as_str()),
            Some(AGENT_MAP_VIEW)
        );

        s.apply_initial_view("w2-account-popover").unwrap();
        assert!(s.account_popover_open);

        s.apply_initial_view("w2-environments-3mode").unwrap();
        assert_eq!(
            s.active_management,
            Some(ManagementView::Environments(EnvTab::Connect))
        );
        assert_eq!(s.remote_connect_mode, RemoteConnectMode::TailscalePairing);

        s.apply_initial_view("w2-portrait").unwrap();
        assert!((s.portrait_fraction - 0.45).abs() < f32::EPSILON);

        s.apply_initial_view("w2-tree").unwrap();
        assert_eq!(s.active_tab, PanelTab::Tree);
        assert!(s.active_management.is_none());

        // PR watch is Waiting (not Running), so AfterCurrentTurn stages locally + pushes Undo toast.
        let staged = StagedHandoff {
            target_route: v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CLAUDE.to_owned(),
                model_key: MODEL_CLAUDE_OPUS.to_owned(),
                pool_key: POOL_CLAUDE.to_owned(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            },
            account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
            display_label: "Claude Opus · Max".to_owned(),
            context_mode: HandoffContextMode::SmartSummary,
            timing: HandoffTiming::AfterCurrentTurn,
        };
        s.handoff_agent_route(AGENT_PR_WATCH, staged, cx);
        assert!(s.staged_handoffs.contains_key(AGENT_PR_WATCH));
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Undo);

        let toast_id = s.toasts[0].id;
        s.set_toast_hovered(toast_id, true, cx);
        assert!(s.toasts[0].hovered);
        s.trigger_toast_action(toast_id, cx);
        assert!(!s.staged_handoffs.contains_key(AGENT_PR_WATCH));
        assert!(s.toasts.is_empty());

        s.toggle_tree_deck("deck-a", cx);
        assert!(s.tree_expanded_decks.contains("deck-a"));
        s.collapse_all_tree_decks(cx);
        assert!(s.tree_expanded_decks.is_empty());

        s.request_reveal_agent(AGENT_MAP_VIEW.to_owned(), cx);
        assert_eq!(
            s.take_pending_reveal_agent().as_deref(),
            Some(AGENT_MAP_VIEW)
        );
        assert_eq!(s.take_pending_reveal_agent(), None);
    });

    store.close();
}

#[gpui::test]
fn wave2_mutations_dispatch_real_seam_a_rpcs_against_shadow(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{
        ACCOUNT_CLAUDE_MAX, AGENT_COORDINATOR, ENV_LOCAL, HARNESS_CLAUDE, HEAD_248,
        MODEL_CLAUDE_OPUS, POOL_CLAUDE, PROJECT_ATLAS,
    };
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

    let watched_before = store.snapshot().prs.get(PR_248).is_some_and(|p| p.watched);
    session.update(cx, |s, cx| {
        s.toggle_watch_pr(PR_248, cx);
        s.approve_pr(PR_248, HEAD_248, cx);
        s.handoff_agent_route(
            AGENT_COORDINATOR,
            StagedHandoff {
                target_route: v1::RouteTarget {
                    environment_id: ENV_LOCAL.to_owned(),
                    harness_key: HARNESS_CLAUDE.to_owned(),
                    model_key: MODEL_CLAUDE_OPUS.to_owned(),
                    pool_key: POOL_CLAUDE.to_owned(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                },
                account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
                display_label: "Claude Opus · Max".to_owned(),
                context_mode: HandoffContextMode::FullContext,
                timing: HandoffTiming::Immediate,
            },
            cx,
        );
        s.create_thread(
            PROJECT_ATLAS.to_owned(),
            v1::WorktreePolicy::SharedCheckout,
            ENV_LOCAL.to_owned(),
            "Verify wave 2 thread creation".to_owned(),
            None,
            cx,
        );
    });

    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(move |snap| {
                snap.prs.get(PR_248).is_some_and(|p| {
                    p.watched != watched_before && p.approved_head_sha.as_deref() == Some(HEAD_248)
                }) && snap
                    .pins
                    .get(AGENT_COORDINATOR)
                    .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX)
                    && snap
                        .missions
                        .values()
                        .any(|m| m.title.contains("Verify wave 2 thread creation"))
            }),
        )
        .await
        .expect("mutations committed in shadow store")
        .expect("store stream alive");
    });

    cx.run_until_parked();
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "PR watch preference saved locally"),
            "expected honest local PR watch toast, got {:?}",
            s.toasts
        );
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "PR approval recorded locally"),
            "expected honest local PR approval toast, got {:?}",
            s.toasts
        );
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "Thread created"),
            "expected Thread created toast, got {:?}",
            s.toasts
        );
    });

    store.close();
}
