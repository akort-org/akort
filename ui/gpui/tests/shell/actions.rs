use crate::ui_sources;
use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    ACCOUNT_NORTH, AGENT_CLIENT, AGENT_QUALITY, CHECK_REPLAY_KEEPS_MARKER, ENV_LOCAL,
    FOLLOW_UP_RECONNECT_TIMER, FOLLOW_UP_REPLAY_TEST, HARNESS_CODEX, HEAD_248, NODE_MAP_VIEW,
    PR_248,
};
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, ScenarioInput, ShadowControls,
    StoreSnapshot, connect, v1,
};
use akort_gpui::layout::{Rect, compute_layout};
use akort_gpui::session::{AgentAction, PanelTab, VIEW_STEMS, WindowSlot, bootstrap_store};
use akort_gpui::views::overlays::{
    MENU_H, MENU_W, PALETTE_MAX_H, PALETTE_W, ROUTE_PICKER_H, ROUTE_PICKER_W, menu_rect,
    palette_rect, route_picker_rect,
};
use akort_gpui::{AkortAssets, RootView};
use akort_ui_session::test_support::{self, interests_live, shadow_session};
use gpui::{AssetSource, TestAppContext};

fn device_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn phase(receipt: &v1::Receipt) -> v1::ReceiptPhase {
    v1::ReceiptPhase::try_from(receipt.phase.expect("receipt phase")).expect("valid phase")
}

fn issue_code(receipt: &v1::Receipt) -> Option<v1::IssueCode> {
    receipt
        .issue
        .as_ref()
        .and_then(|issue| issue.code)
        .and_then(|code| v1::IssueCode::try_from(code).ok())
}

async fn started_shadow() -> (Arc<dyn AkortClient>, ShadowControls, AkortStore, String) {
    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let controls = connected.shadow.clone().expect("shadow controls");
    let store = AkortStore::new(connected.client.clone(), device_scope());
    let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
    (connected.client, controls, store, mission_id)
}

async fn wait_until(
    store: &AkortStore,
    pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) -> Arc<StoreSnapshot> {
    tokio::time::timeout(Duration::from_secs(5), store.wait_for(pred))
        .await
        .expect("timed out waiting for store projection")
        .expect("store stream alive")
}

#[tokio::test]
async fn recovery_banner_projection_is_monotonic_against_delayed_attempt_page() {
    let (client, controls, store, _mission) = started_shadow().await;
    let leads = vec![AGENT_CLIENT.to_owned(), AGENT_QUALITY.to_owned()];
    controls
        .inject(ScenarioInput::LinkUp {
            recovery_paused: leads,
        })
        .await
        .expect("inject LinkUp");

    let snapshot = wait_until(&store, |s| s.recovery_banner().is_some()).await;
    let banner = snapshot.recovery_banner().expect("recovery banner visible");
    assert_eq!((banner.unresolved_count, banner.total_leads), (2, 2));

    let delayed_page = client
        .resume_all(v1::ResumeAllRequest {
            recovery_id: banner.recovery_id.clone(),
            lead_ids: vec![AGENT_CLIENT.to_owned()],
            idempotency_key: uuid::Uuid::now_v7().to_string(),
        })
        .await
        .expect("first resume_all succeeds");
    assert_eq!(delayed_page.remaining_unresolved, 1);

    let final_page = store
        .resume_all(&banner.recovery_id, vec![AGENT_QUALITY.to_owned()])
        .await
        .expect("second resume_all succeeds");
    assert_eq!(final_page.remaining_unresolved, 0);

    let rid = banner.recovery_id.clone();
    wait_until(&store, move |s| {
        s.recovery_batches
            .get(&rid)
            .is_some_and(|b| b.unresolved_count == 0)
    })
    .await;
    assert!(
        store.snapshot().recovery_banner().is_none(),
        "confirmed zero-count batch clears the banner"
    );

    store.merge_resume_outcomes(&delayed_page);
    let after = store.snapshot();
    assert!(
        after.recovery_banner().is_none(),
        "delayed attempt page with remaining_unresolved > 0 must never reopen a cleared banner"
    );
    assert_eq!(
        after.recovery_batches[&banner.recovery_id].unresolved_count,
        0
    );
    let outcome = &after.recovery_outcomes[&(banner.recovery_id.clone(), AGENT_CLIENT.to_owned())];
    assert_eq!(
        outcome.status,
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed as i32)
    );
    store.close();
}

#[tokio::test]
async fn review_submit_triage_gate_blocks_and_unblocks_land_lane() {
    let (_client, controls, store, _mission) = started_shadow().await;

    assert_eq!(store.snapshot().untriaged(NODE_MAP_VIEW).len(), 2);
    let gate_before = store.lane_gate(NODE_MAP_VIEW).await.expect("lane gate");
    assert!(!gate_before.eligible);
    assert!(gate_before.blocker_count >= 2);
    let blocked = store
        .land_lane(NODE_MAP_VIEW, HEAD_248)
        .await
        .expect("land_lane returns receipt");
    assert_eq!(phase(&blocked), v1::ReceiptPhase::Rejected);
    assert_eq!(issue_code(&blocked), Some(v1::IssueCode::GateBlocked));

    for (index, finding_id) in [FOLLOW_UP_RECONNECT_TIMER, FOLLOW_UP_REPLAY_TEST]
        .into_iter()
        .enumerate()
    {
        let triaged = store
            .triage_finding(
                finding_id,
                v1::TriageDisposition::Deferred,
                Some("Deferred to follow-up wave".to_owned()),
                None,
            )
            .await
            .expect("triage finding");
        assert_eq!(phase(&triaged), v1::ReceiptPhase::Completed);
        wait_until(&store, move |s| {
            s.untriaged(NODE_MAP_VIEW).len() == 1 - index
        })
        .await;
    }

    let gate_after_triage = store
        .lane_gate(NODE_MAP_VIEW)
        .await
        .expect("lane gate after triage");
    assert!(!gate_after_triage.eligible);
    assert_eq!(
        gate_after_triage.blocker_count, 1,
        "only the failing check should remain after both follow-ups are triaged"
    );

    controls
        .inject(ScenarioInput::CiCheck {
            pr_id: PR_248.to_owned(),
            check_name: CHECK_REPLAY_KEEPS_MARKER.to_owned(),
            status: v1::CheckStatus::Success,
        })
        .await
        .expect("inject green check");
    let gate_green = store
        .lane_gate(NODE_MAP_VIEW)
        .await
        .expect("lane gate green");
    assert!(gate_green.eligible);
    assert_eq!(gate_green.blocker_count, 0);

    let landed = store
        .land_lane(NODE_MAP_VIEW, HEAD_248)
        .await
        .expect("land_lane succeeds once triage and checks clear");
    assert_ne!(phase(&landed), v1::ReceiptPhase::Rejected);
    store.close();
}

#[tokio::test]
async fn account_lifecycle_graceful_drain_keeps_active_pins_intact() {
    use v1::AccountDrainPolicy::AccountDrainKeepPins;
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusDraining};

    let (_client, _controls, store, _mission) = started_shadow().await;
    let north_pins = |s: &StoreSnapshot| -> Vec<(String, u64)> {
        s.pins
            .values()
            .filter(|p| p.account_key == ACCOUNT_NORTH)
            .map(|p| (p.agent_id.clone(), p.generation))
            .collect()
    };

    let pins_before = north_pins(&store.snapshot());
    assert!(
        !pins_before.is_empty(),
        "fixture seeds active pins on Atlas North"
    );

    let drained = store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            AccountStatusDraining,
            AccountDrainKeepPins,
        )
        .await
        .expect("set draining");
    assert_eq!(phase(&drained), v1::ReceiptPhase::Completed);

    let snapshot = wait_until(&store, |s| {
        s.accounts[ACCOUNT_NORTH].status == Some(AccountStatusDraining as i32)
            && s.pending.is_empty()
    })
    .await;
    assert_eq!(
        north_pins(&snapshot),
        pins_before,
        "KEEP_PINS drain must preserve every active pin"
    );

    let reactivated = store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            AccountStatusActive,
            AccountDrainKeepPins,
        )
        .await
        .expect("reactivate");
    assert_eq!(phase(&reactivated), v1::ReceiptPhase::Completed);
    let snapshot = wait_until(&store, |s| {
        s.accounts[ACCOUNT_NORTH].status == Some(AccountStatusActive as i32) && s.pending.is_empty()
    })
    .await;
    assert_eq!(north_pins(&snapshot), pins_before);
    store.close();
}

#[test]
fn zero_cut_hygiene_check_forbids_banned_ui_copy() {
    let banned = [
        "Shift+Enter",
        "Snooze",
        "Settled",
        "Unsettle",
        "Barrier armed",
        "Hand-up",
        "Launch 4 + ACP",
        "Origin WAL",
    ];
    let mut violations = Vec::new();
    for path in ui_sources::ui_sources() {
        let content = fs::read_to_string(&path).expect("read source file");
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            for term in banned {
                if line.contains(term) {
                    violations.push(format!(
                        "{}:{}: banned term `{term}`",
                        path.display(),
                        idx + 1
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "CUTS hygiene violations found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn view_stems_and_overlay_geometry_contracts() {
    assert_eq!(VIEW_STEMS.len(), 63);
    let unique: BTreeSet<&str> = VIEW_STEMS.iter().copied().collect();
    assert_eq!(unique.len(), 63, "all 63 view stems must be unique");
    for stem in VIEW_STEMS {
        assert!(!stem.ends_with("-dark"), "stem `{stem}` must omit -dark");
        if matches!(stem, "imports" | "usage") {
            continue;
        }
        let (prefix, suffix) = stem.split_once('-').expect("each stem has prefix and slug");
        let is_board_num = prefix.len() == 3 && prefix.chars().all(|c| c.is_ascii_digit());
        let is_family = matches!(prefix, "w2" | "settings");
        assert!(
            is_board_num || is_family,
            "stem `{stem}` prefix must be 3 digits, `w2` or `settings`"
        );
        assert!(!suffix.is_empty());
    }
    for required in [
        "125-route-picker",
        "129-command-palette",
        "130-agent-menu",
        "131-inline-agent-chat",
        "w2-tree",
        "w2-new-thread-popover",
        "w2-context-handoff",
        "w2-account-popover",
        "settings-machines",
        "w2-portrait",
        "w2-4k",
        "w2-onboarding-connect",
        "w2-onboarding-project",
        "w2-onboarding-launch",
        "w2-command-center-drawer",
    ] {
        assert!(
            unique.contains(required),
            "missing required board stem `{required}`"
        );
    }

    let layout = compute_layout(1440.0, 900.0, false, false);
    assert_eq!(
        palette_rect(&layout),
        Rect::new(400.0, 162.0, PALETTE_W, PALETTE_MAX_H),
        "board 129 places the 640x480 palette at (400, 162)"
    );

    let picker = route_picker_rect(&layout);
    assert_eq!((picker.w, picker.h), (ROUTE_PICKER_W, ROUTE_PICKER_H));
    assert!(picker.x >= 0.0 && picker.right() <= layout.window.w);
    assert!(picker.y >= layout.chrome.bottom() && picker.bottom() <= layout.window.h);

    let normal_menu = menu_rect(&layout, (1096.0, 412.0), MENU_H);
    assert_eq!(normal_menu, Rect::new(1096.0, 412.0, MENU_W, MENU_H));
    let flipped_menu = menu_rect(&layout, (1400.0, 860.0), MENU_H);
    assert_eq!(
        flipped_menu,
        Rect::new(1400.0 - MENU_W, 860.0 - MENU_H, MENU_W, MENU_H),
        "context menu flips inside window bounds near right/bottom edges"
    );
}

#[test]
fn agent_menu_has_ten_actions_with_switch_model_and_destructive_ones_isolated_last() {
    assert_eq!(AgentAction::ALL.len(), 10);
    let unique: std::collections::HashSet<AgentAction> = AgentAction::ALL.into_iter().collect();
    assert_eq!(unique.len(), 10, "menu actions must be unique");
    assert_eq!(AgentAction::ALL[4], AgentAction::SwitchModel);
    assert!(!AgentAction::SwitchModel.is_destructive());
    let destructive: Vec<AgentAction> = AgentAction::ALL
        .into_iter()
        .filter(|a| a.is_destructive())
        .collect();
    assert_eq!(
        destructive,
        vec![AgentAction::RestartFresh, AgentAction::StopAgentOrSubtree]
    );
    assert_eq!(
        &AgentAction::ALL[8..],
        &[AgentAction::RestartFresh, AgentAction::StopAgentOrSubtree],
        "destructive actions sit at the bottom"
    );
    assert!(AgentAction::ALL[..8].iter().all(|a| !a.is_destructive()));
}

#[test]
fn akort_assets_load_all_icons_and_reject_unknown_paths() {
    let assets = AkortAssets;
    let listed = assets.list("icons/").expect("list icons");
    assert_eq!(listed.len(), 110);
    for path in &listed {
        let bytes = assets
            .load(path)
            .expect("load succeeds")
            .unwrap_or_else(|| panic!("listed icon `{path}` must load"));
        assert!(bytes.starts_with(b"<svg "), "`{path}` is not an svg");
    }
    assert!(
        assets
            .load("icons/not-a-real-icon.svg")
            .expect("load")
            .is_none()
    );
    assert!(assets.load("fonts/x.ttf").expect("load").is_none());
}

#[gpui::test]
fn agent_click_opens_inline_chat_and_only_pop_out_detaches(cx: &mut TestAppContext) {
    let (rt, _, session) = shadow_session(cx);
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));

    session.update(vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
        assert!(s.inline_agent.is_some());
        assert_eq!(s.active_tab, PanelTab::Tree);
        assert_eq!(s.window_registry.len(), 0, "inline open creates no window");
    });
    vcx.run_until_parked();
    let focused = vcx.update(|window, cx| window.focused(cx));
    assert!(!session.read_with(vcx, |s, _| s.projects_loaded || interests_live(s)));
    test_support::wait_until(vcx, &rt, &session, |s| {
        s.projects_loaded && interests_live(s)
    });
    assert!(vcx.update(|window, cx| window.focused(cx)) == focused);
    session.read_with(vcx, |s, _| {
        let inline = s.inline_agent.as_ref().expect("inline chat stays open");
        assert_eq!(inline.agent_id, AGENT_CLIENT);
        assert_eq!(s.active_tab, PanelTab::Tree);
        assert_eq!(s.window_registry.len(), 0, "loading creates no window");
    });

    let target = session.read_with(vcx, |s, _| {
        s.resolve_agent_target(AGENT_CLIENT).expect("target")
    });
    session.update(vcx, |s, cx| {
        assert!(s.dispatch_agent_action_without_window(target, AgentAction::OpenInline, cx));
        assert!(s.inline_agent.is_some());
        assert_eq!(s.window_registry.len(), 0);
    });

    let target = session.read_with(vcx, |s, _| {
        s.resolve_agent_target(AGENT_CLIENT).expect("target")
    });
    vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            s.dispatch_agent_action(target, AgentAction::PopOutWindow, window, cx);
        });
    });
    session.read_with(vcx, |s, _| {
        assert_eq!(s.window_registry.len(), 1, "only PopOutWindow detaches");
        assert!(s.inline_agent.is_some(), "pop-out keeps inline chat intact");
    });
    test_support::wait_until(vcx, &rt, &session, |s| {
        let mut slots = s.window_registry.values();
        slots.all(|slot| matches!(slot, WindowSlot::Open(_))) && interests_live(s)
    });
    session.read_with(vcx, |s, _| {
        assert_eq!(s.window_registry.len(), 1, "the pop-out stays open");
        let inline = s.inline_agent.as_ref().expect("inline chat stays open");
        assert_eq!(inline.agent_id, AGENT_CLIENT);
    });
}
