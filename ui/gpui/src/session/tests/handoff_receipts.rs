//! How a deferred route switch settles on its receipt.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::AGENT_MAP_VIEW;
use akort_client::{AkortStore, ScenarioInput};
use gpui::AppContext as _;

use crate::session::{
    DesktopSession, HandoffContextMode, HandoffTiming, StagedHandoff, ToastKind, bootstrap_store,
};
use crate::v1;

#[gpui::test]
fn deferred_next_turn_receipt_clears_on_rejection_without_pin_bump_and_ignores_unrelated_rollover(
    cx: &mut gpui::TestAppContext,
) {
    use akort_client::shadow::atlas::{
        ACCOUNT_CLAUDE_MAX, ACCOUNT_NORTH, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS,
        POOL_CLAUDE,
    };
    use akort_client::{BackendMode, DeviceScope, connect};

    let claude_next_turn = StagedHandoff {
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

    // (a) Terminal Rejected receipt with unchanged pin.generation clears queued pill + pushes Error toast.
    {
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
        let shadow_ctl = shadow.clone().expect("shadow controls");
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

        let pin_gen_before = store
            .snapshot()
            .pins
            .get(AGENT_MAP_VIEW)
            .map_or(0, |p| p.generation);
        session.update(cx, |s, cx| {
            s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        let cmd_id = session.read_with(cx, |s, _| {
            assert!(s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(s.is_handoff_backend_queued(AGENT_MAP_VIEW));
            s.backend_queued_command_id(AGENT_MAP_VIEW)
                .expect("queued handoff must track command_id")
                .to_owned()
        });

        let wait_cmd_id = cmd_id.clone();
        rt.block_on(async {
            shadow_ctl
                .inject(ScenarioInput::MacroQuotaExhausted {
                    account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
                })
                .await
                .expect("exhaust target account");
            shadow_ctl
                .inject(ScenarioInput::TurnBoundary {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                })
                .await
                .expect("advance turn boundary");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.receipts
                        .get(&wait_cmd_id)
                        .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
                }),
            )
            .await
            .expect("terminal Rejected receipt arrives")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert_eq!(
                s.snapshot
                    .pins
                    .get(AGENT_MAP_VIEW)
                    .map_or(0, |p| p.generation),
                pin_gen_before,
                "pin.generation must remain unchanged when target account is blocked"
            );
            assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
            assert!(
                s.toasts.iter().any(|t| {
                    t.kind == ToastKind::Error && t.title.as_ref().contains("blocked")
                }),
                "expected Error toast with rejection detail, got {:?}",
                s.toasts
            );
            assert!(
                !s.toasts
                    .iter()
                    .any(|t| t.title.as_ref().contains("Switched route")),
                "rejected deferred switch must never announce Switched route: {:?}",
                s.toasts
            );
        });
        store.close();
    }

    // (b) Unrelated rollover pin bump while command receipt is still Accepted must not falsely announce Switched route.
    {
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
        let shadow_ctl = shadow.clone().expect("shadow controls");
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

        let pin_gen_before = store
            .snapshot()
            .pins
            .get(AGENT_MAP_VIEW)
            .map_or(0, |p| p.generation);
        session.update(cx, |s, cx| {
            s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        let cmd_id = session.read_with(cx, |s, _| {
            s.backend_queued_command_id(AGENT_MAP_VIEW)
                .expect("queued handoff must track command_id")
                .to_owned()
        });

        rt.block_on(async {
            shadow_ctl
                .inject(ScenarioInput::MacroQuotaExhausted {
                    account_key: ACCOUNT_NORTH.to_owned(),
                })
                .await
                .expect("exhaust current account to trigger rollover");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.pins
                        .get(AGENT_MAP_VIEW)
                        .is_some_and(|p| p.generation > pin_gen_before)
                }),
            )
            .await
            .expect("unrelated rollover bumps pin.generation")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert_eq!(
                s.snapshot.receipts.get(&cmd_id).and_then(|r| r.phase),
                Some(v1::ReceiptPhase::Accepted as i32),
                "command receipt must still be Accepted after unrelated rollover"
            );
            assert!(
                s.staged_handoffs.contains_key(AGENT_MAP_VIEW)
                    && s.is_handoff_backend_queued(AGENT_MAP_VIEW),
                "unrelated rollover pin bump must not prematurely clear queued handoff"
            );
            assert!(
                !s.toasts
                    .iter()
                    .any(|t| t.title.as_ref().contains("Switched route")),
                "unrelated rollover pin bump must never announce Switched route: {:?}",
                s.toasts
            );
        });

        let wait_cmd_id = cmd_id.clone();
        rt.block_on(async {
            shadow_ctl
                .inject(ScenarioInput::TurnBoundary {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                })
                .await
                .expect("advance turn boundary");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.receipts
                        .get(&wait_cmd_id)
                        .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
                }),
            )
            .await
            .expect("stale pending switch settles as Rejected")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
            assert!(
                s.toasts.iter().any(|t| {
                    t.kind == ToastKind::Error && t.title.as_ref().contains("revision conflict")
                }),
                "expected revision conflict Error toast after rollover, got {:?}",
                s.toasts
            );
            assert!(
                !s.toasts
                    .iter()
                    .any(|t| t.title.as_ref().contains("Switched route")),
                "rejected switch after rollover must never announce Switched route: {:?}",
                s.toasts
            );
        });
        store.close();
    }

    // (c) Terminal Completed receipt at TurnBoundary clears queued pill and pushes Switched route toast.
    {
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
        let shadow_ctl = shadow.clone().expect("shadow controls");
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
            s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        let cmd_id = session.read_with(cx, |s, _| {
            s.backend_queued_command_id(AGENT_MAP_VIEW)
                .expect("queued handoff must track command_id")
                .to_owned()
        });

        let wait_cmd_id = cmd_id.clone();
        rt.block_on(async {
            shadow_ctl
                .inject(ScenarioInput::TurnBoundary {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                })
                .await
                .expect("advance turn boundary");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.receipts
                        .get(&wait_cmd_id)
                        .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Completed as i32))
                }),
            )
            .await
            .expect("terminal Completed receipt arrives")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
            assert!(
                s.toasts.iter().any(|t| {
                    t.kind == ToastKind::Info && t.title.as_ref().contains("Switched route")
                }),
                "expected Switched route Info toast on Completed receipt, got {:?}",
                s.toasts
            );
        });
        store.close();
    }

    // (d) A rejected second handoff for the same agent must NOT clear an earlier accepted NextTurn command.
    {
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
        let shadow_ctl = shadow.clone().expect("shadow controls");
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

        // First handoff is accepted and queued for next turn.
        session.update(cx, |s, cx| {
            s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        let first_cmd_id = session.read_with(cx, |s, _| {
            s.backend_queued_command_id(AGENT_MAP_VIEW)
                .expect("first queued handoff must track command_id")
                .to_owned()
        });

        // Second handoff for the same agent targets a nonexistent model and is rejected.
        let bad_handoff = StagedHandoff {
            target_route: v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: "claude".to_owned(),
                model_key: "model-does-not-exist".to_owned(),
                pool_key: "claude-max".to_owned(),
                effort_key: None,
                execution_mode: None,
            },
            account_key: String::new(),
            display_label: "Missing model".to_owned(),
            context_mode: HandoffContextMode::SmartSummary,
            timing: HandoffTiming::AfterCurrentTurn,
        };
        session.update(cx, |s, cx| {
            s.handoff_agent_route(AGENT_MAP_VIEW, bad_handoff, cx);
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        // Earlier accepted NextTurn handoff must remain intact while the rejection surfaces an error toast.
        session.read_with(cx, |s, _| {
            assert_eq!(
                s.backend_queued_command_id(AGENT_MAP_VIEW),
                Some(first_cmd_id.as_str()),
                "rejected second handoff must not clear an earlier accepted command"
            );
            assert_eq!(
                s.staged_handoffs
                    .get(AGENT_MAP_VIEW)
                    .map(|h| h.display_label.as_str()),
                Some("Claude Opus · Max"),
                "earlier accepted staged handoff label must remain visible"
            );
            assert!(
                s.toasts.iter().any(|t| t.kind == ToastKind::Error),
                "rejected second handoff must still surface an error toast"
            );
        });

        // Advancing TurnBoundary still settles the first accepted handoff cleanly.
        let wait_cmd_id = first_cmd_id.clone();
        rt.block_on(async {
            shadow_ctl
                .inject(ScenarioInput::TurnBoundary {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                })
                .await
                .expect("advance turn boundary");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.receipts
                        .get(&wait_cmd_id)
                        .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Completed as i32))
                }),
            )
            .await
            .expect("first command settles Completed at turn boundary")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
        });
        store.close();
    }
}
