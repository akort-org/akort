//! Undoing a deferred route switch before and after the backend queues it.

use std::sync::Arc;
use std::time::Duration;

use akort_client::AkortStore;
use akort_client::shadow::atlas::AGENT_MAP_VIEW;
use gpui::AppContext as _;

use crate::session::{
    DesktopSession, HandoffContextMode, HandoffTiming, StagedHandoff, ToastKind, ToastUndoAction,
    bootstrap_store,
};
use crate::v1;
use akort_ui_kit::theme::AgentState;

#[gpui::test]
fn deferred_after_turn_handoff_separates_local_undo_from_backend_queued_info(
    cx: &mut gpui::TestAppContext,
) {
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

    let next_turn_handoff = StagedHandoff {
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

    // Client-side staged handoff (non-running agent) supports Undo and cancels cleanly.
    let local_undo_toast_id = session.update(cx, |s, cx| {
        assert_ne!(
            s.agent(AGENT_PR_WATCH)
                .and_then(DesktopSession::agent_state),
            Some(AgentState::Running)
        );
        s.handoff_agent_route(AGENT_PR_WATCH, next_turn_handoff.clone(), cx);
        assert!(s.staged_handoffs.contains_key(AGENT_PR_WATCH));
        assert!(!s.is_handoff_backend_queued(AGENT_PR_WATCH));
        let toast = s
            .toasts
            .iter()
            .find(|t| t.kind == ToastKind::Undo)
            .expect("client-side staged handoff must push an Undo toast");
        assert_eq!(
            toast.undo,
            Some(ToastUndoAction::CancelStagedHandoff {
                agent_id: AGENT_PR_WATCH.to_owned(),
            })
        );
        toast.id
    });
    session.update(cx, |s, cx| {
        s.trigger_toast_action(local_undo_toast_id, cx);
    });
    session.read_with(cx, |s, _| {
        assert!(!s.staged_handoffs.contains_key(AGENT_PR_WATCH));
        assert!(!s.is_handoff_backend_queued(AGENT_PR_WATCH));
    });

    // Backend-accepted NextTurn switch (running agent) pushes a non-undoable Info toast.
    let pin_gen_before = store
        .snapshot()
        .pins
        .get(AGENT_MAP_VIEW)
        .map_or(0, |p| p.generation);
    session.update(cx, |s, cx| {
        assert_eq!(
            s.agent(AGENT_MAP_VIEW)
                .and_then(DesktopSession::agent_state),
            Some(AgentState::Running)
        );
        s.handoff_agent_route(AGENT_MAP_VIEW, next_turn_handoff.clone(), cx);
    });

    rt.block_on(async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    });
    cx.run_until_parked();

    session.read_with(cx, |s, _| {
        assert!(
            s.staged_handoffs.contains_key(AGENT_MAP_VIEW),
            "deferred Accepted receipt must keep queued handoff entry visible"
        );
        assert!(
            s.is_handoff_backend_queued(AGENT_MAP_VIEW),
            "deferred Accepted receipt must mark entry as backend-queued"
        );
        assert!(
            !s.toasts
                .iter()
                .any(|t| t.title.as_ref().contains("Switched route")),
            "deferred Accepted receipt must never claim Switched route: {:?}",
            s.toasts
        );
        let toast = s
            .toasts
            .iter()
            .find(|t| t.title.as_ref() == "Route switch queued for next turn")
            .expect("expected deferred handoff info toast");
        assert_eq!(toast.kind, ToastKind::Info);
        assert_eq!(toast.undo, None);
        assert_eq!(toast.action_label, None);
    });

    // Local cancel must not clear a backend-queued switch; only a terminal receipt clears it.
    let queued_cmd_id = session.read_with(cx, |s, _| {
        s.backend_queued_command_id(AGENT_MAP_VIEW)
            .expect("backend-queued switch must track command_id")
            .to_owned()
    });
    session.update(cx, |s, cx| {
        s.cancel_staged_handoff(AGENT_MAP_VIEW, cx);
    });
    session.read_with(cx, |s, _| {
        assert!(s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
        assert!(s.is_handoff_backend_queued(AGENT_MAP_VIEW));
    });

    rt.block_on(async {
        store
            .set_agent_route(
                AGENT_MAP_VIEW,
                next_turn_handoff.target_route.clone(),
                v1::ContextPolicy::Compact,
                v1::RouteApplyTiming::Immediate,
                Some(ACCOUNT_CLAUDE_MAX.to_owned()),
            )
            .await
            .expect("pin advancing switch succeeds");
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(move |snap| {
                snap.pins
                    .get(AGENT_MAP_VIEW)
                    .is_some_and(|p| p.generation > pin_gen_before)
                    && snap
                        .receipts
                        .get(&queued_cmd_id)
                        .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
            }),
        )
        .await
        .expect("superseded receipt settles")
        .expect("store stream alive");
    });
    cx.run_until_parked();
    session.read_with(cx, |s, _| {
        assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
        assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
    });

    session.update(cx, |s, cx| {
        s.open_new_thread_popover(cx);
        s.create_thread(
            "proj-nonexistent".to_owned(),
            v1::WorktreePolicy::IsolatedPerLane,
            s.default_interaction_mode,
            ENV_LOCAL.to_owned(),
            "Should preserve popover on error".to_owned(),
            None,
            cx,
        );
    });
    rt.block_on(async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    });
    cx.run_until_parked();
    session.read_with(cx, |s, _| {
        assert!(
            s.new_thread_popover_open,
            "rejected CreateMission must keep popover open"
        );
        assert!(!s.new_thread_submitting);
        assert!(
            s.toasts.iter().any(|t| t.kind == ToastKind::Error),
            "rejected CreateMission must push an Error toast"
        );
    });

    store.close();
}
