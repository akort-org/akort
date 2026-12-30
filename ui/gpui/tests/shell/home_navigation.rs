use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_CLIENT, ENV_LOCAL};
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect, v1};
use akort_gpui::RootView;
use akort_gpui::layout::{
    LayoutMode, PORTRAIT_TOP_FRACTION, READING_MAX, compute_layout, compute_layout_full,
    compute_layout_with_split,
};
use akort_gpui::session::{
    DesktopSession, ManagementView, OnboardingStep, PanelTab, bootstrap_store,
};
use akort_gpui::views::shell::layout_for;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

const HOME: Option<ManagementView> = Some(ManagementView::Home);

fn open_root(
    cx: &mut TestAppContext,
    seeded: bool,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: if seeded { ENV_LOCAL } else { "env-fresh-test" }.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        let mission_id = if seeded {
            bootstrap_store(&store).await.expect("bootstraps")
        } else {
            String::new()
        };
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
        s.projects_loaded = true;
        prepare(&mut s);
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, vcx)
}

fn project(id: &str) -> v1::Project {
    v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-fresh-test".to_owned(),
        }),
        name: "Acme".to_owned(),
        ..Default::default()
    }
}

#[gpui::test]
fn open_home_closes_other_layers_and_escape_returns_to_the_thread(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    let mission = session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), None);
        s.active_mission_id.clone()
    });
    session.update(&mut vcx, |s, cx| {
        s.reopen_settings(cx);
        s.set_drawer_open(true, cx);
        s.toggle_account_popover(cx);
        s.open_route_picker_for(None, cx);
        s.open_home(cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, HOME);
        assert!(s.full_page_open());
        assert!(!s.settings_open && !s.drawer_open);
        assert!(!s.main_window_overlay_open());
        assert_eq!(s.active_popout_key(), None);
    });
    vcx.simulate_keystrokes("escape");
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), None);
        assert_eq!(s.active_mission_id, mission);
        assert!(s.active_mission().is_some());
    });
}

#[gpui::test]
fn open_home_loads_projects_when_they_are_missing(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    let rt = session.update(&mut vcx, |s, cx| {
        s.projects_loaded = false;
        s.open_home(cx);
        s.rt.clone()
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut pass = 0u32;
    loop {
        vcx.run_until_parked();
        if session.read_with(&vcx, |s, _| s.projects_loaded) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            if pass >= 32 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });
        pass = pass.saturating_add(1);
    }
    assert!(session.read_with(&vcx, |s, _| s.projects_loaded));
}

#[gpui::test]
fn missing_thread_lands_on_home_and_a_real_one_leaves_it(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    let mission = session.read_with(&vcx, |s, _| s.active_mission_id.clone());
    session.update(&mut vcx, |s, cx| {
        s.set_tab(PanelTab::Plan, cx);
        s.select_mission("mission-gone".to_owned(), cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert_eq!(s.visible_management(), HOME);
    });
    session.update(&mut vcx, |s, cx| s.select_mission(mission, cx));
    session.read_with(&vcx, |s, _| assert!(!s.full_page_open()));
}

#[gpui::test]
fn boot_and_closed_pages_without_a_thread_show_home(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, false, |s| {
        Arc::make_mut(&mut s.projects).push(project("project-acme"))
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert_eq!(s.visible_management(), HOME, "boot");
    });
    session.update(&mut vcx, |s, cx| {
        s.open_management(Some(ManagementView::Docs), cx);
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), Some(ManagementView::Docs));
    });
    vcx.simulate_keystrokes("escape");
    session.read_with(&vcx, |s, _| assert_eq!(s.visible_management(), HOME));

    session.update(&mut vcx, |s, cx| s.reopen_settings(cx));
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), None, "settings replaces Home");
        assert!(s.full_page_open());
    });
    vcx.simulate_keystrokes("escape");
    session.read_with(&vcx, |s, _| assert_eq!(s.visible_management(), HOME));
}

#[gpui::test]
fn cross_thread_tabs_stay_reachable_without_a_thread(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, false, |s| {
        Arc::make_mut(&mut s.projects).push(project("project-acme"))
    });
    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| assert!(!s.full_page_open()));
    session.update(&mut vcx, |s, cx| s.back_to_tree(cx));
    session.read_with(&vcx, |s, _| assert_eq!(s.visible_management(), HOME));

    session.update(&mut vcx, |s, cx| {
        s.set_tab(PanelTab::NeedsYou, cx);
        s.open_management(Some(ManagementView::Schedules), cx);
        s.open_management(None, cx);
    });
    session.read_with(&vcx, |s, _| assert_eq!(s.visible_management(), HOME));
}

#[gpui::test]
fn fresh_install_opens_step_01_and_closing_it_reveals_home(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, false, |_| {});
    session.read_with(&vcx, |s, _| {
        assert_eq!(
            s.visible_management(),
            Some(ManagementView::Onboarding(OnboardingStep::Connect))
        );
    });
    session.update(&mut vcx, |s, cx| s.open_management(None, cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert_eq!(s.visible_management(), HOME);
    });
}

#[gpui::test]
fn onboarding_wins_over_an_explicit_home_on_a_fresh_install(cx: &mut TestAppContext) {
    let (session, vcx) = open_root(cx, false, |s| s.active_management = HOME);
    session.read_with(&vcx, |s, _| {
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Connect))
        );
    });
}

#[gpui::test]
fn tabs_inline_agents_and_reveals_restore_a_collapsed_panel(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| s.toggle_panel(cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.panel_collapsed);
        let layout = layout_for(s, 1440.0, 900.0);
        assert!(!layout.panel_visible());
        assert!(layout.reading_column.w <= READING_MAX);
    });

    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::Tree, cx));
    assert!(!session.read_with(&vcx, |s, _| s.panel_collapsed));

    session.update(&mut vcx, |s, cx| {
        s.set_panel_collapsed(true, cx);
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
        assert!(!s.panel_collapsed);
        s.set_panel_collapsed(true, cx);
        s.request_reveal_agent(AGENT_CLIENT.to_owned(), cx);
        assert!(!s.panel_collapsed);
        s.set_panel_collapsed(true, cx);
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("ctrl-1");
    session.read_with(&vcx, |s, _| {
        assert!(!s.panel_collapsed, "the Tree shortcut restores the panel");
    });
}

#[gpui::test]
fn settings_is_a_full_page_in_both_orientations(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| {
        s.set_panel_collapsed(true, cx);
        s.reopen_settings(cx);
    });
    for (w, h) in [(1440.0, 900.0), (1080.0, 1920.0)] {
        vcx.simulate_resize(size(px(w), px(h)));
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            let layout = layout_for(s, w, h);
            let detail = layout
                .management_detail
                .expect("settings uses the page area");
            assert_eq!(detail.right(), w);
            if layout.mode == LayoutMode::Portrait {
                assert_eq!(detail.w, w);
            }
        });
    }
    vcx.simulate_keystrokes("escape");
    session.read_with(&vcx, |s, _| {
        assert!(!s.settings_open && !s.full_page_open());
        assert!(s.panel_collapsed, "settings keeps the panel preference");
    });
}

#[gpui::test]
fn capture_stems_present_state_without_touching_the_store(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_root(cx, true, |_| {});
    let open = session.read_with(&vcx, |s, _| s.snapshot.open_requests().len());
    assert!(open > 0);
    session.update(&mut vcx, |s, _| {
        s.apply_initial_view("w2-home-zero").unwrap();
        assert_eq!(s.visible_management(), HOME);
        assert!(s.owner_requests().is_empty());
        assert_eq!(s.snapshot.open_requests().len(), open);

        s.apply_initial_view("w2-home").unwrap();
        assert_eq!(s.owner_requests().len(), open);

        s.apply_initial_view("w2-thread-focus").unwrap();
        assert!(s.panel_collapsed && !s.full_page_open());

        s.apply_initial_view("settings-app").unwrap();
        assert!(s.settings_open && !s.panel_collapsed);

        s.apply_initial_view("w2-schedules").unwrap();
        assert_eq!(s.active_management, Some(ManagementView::Schedules));

        s.apply_initial_view("w2-docs").unwrap();
        assert_eq!(s.active_management, Some(ManagementView::Docs));

        s.apply_initial_view("w2-inspector").unwrap();
        assert_eq!(s.active_tab, PanelTab::Details);
        assert_eq!(s.active_management, None);
    });
}

#[test]
fn collapsed_panel_gives_its_width_to_a_centred_coordinator() {
    for (w, h) in [
        (900.0, 700.0),
        (1280.0, 800.0),
        (1440.0, 900.0),
        (1920.0, 1080.0),
        (2560.0, 1440.0),
        (3840.0, 2160.0),
    ] {
        for folded in [false, true] {
            let open = compute_layout(w, h, folded, false);
            let l = compute_layout_full(w, h, folded, false, true, PORTRAIT_TOP_FRACTION);
            assert_eq!(l.rail.map_or(0.0, |r| r.w) + l.coordinator.w, w);
            assert_eq!((l.coordinator.y, l.coordinator.h), (40.0, h - 74.0));
            assert_eq!(l.composer.bottom(), open.composer.bottom());
            assert!(open.panel_visible() && !l.panel_visible());
            assert_eq!(l.rail, open.rail);
            assert_eq!((l.panel.x, l.panel.w), (w, 0.0));
            assert_eq!((l.panel_body.w, l.panel_toolbar.w), (0.0, 0.0));
            assert_eq!(l.coordinator.right(), w);
            assert!(l.reading_column.w <= READING_MAX);
            assert_eq!(l.composer.x, l.reading_column.x);
            assert_eq!(l.composer.w, l.reading_column.w);
            let left = l.reading_column.x - l.coordinator.x;
            let right = l.coordinator.right() - l.reading_column.right();
            assert!((left - right).abs() <= 1.0, "off centre: {left} vs {right}");
        }
        assert_eq!(
            compute_layout_full(w, h, false, false, false, PORTRAIT_TOP_FRACTION),
            compute_layout(w, h, false, false)
        );
        assert_eq!(
            compute_layout_full(w, h, false, true, true, PORTRAIT_TOP_FRACTION),
            compute_layout(w, h, false, true),
            "management pages ignore the collapsed panel"
        );
    }
}

#[test]
fn portrait_ignores_the_collapsed_panel() {
    for (w, h) in [(1080.0, 1920.0), (640.0, 860.0)] {
        for management in [false, true] {
            assert_eq!(
                compute_layout_full(w, h, false, management, true, 0.45),
                compute_layout_with_split(w, h, false, management, 0.45)
            );
        }
    }
}
