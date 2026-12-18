use std::sync::Arc;
use std::time::Duration;

use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
use akort_gpui::RootView;
use akort_gpui::layout::{
    LayoutMode, LayoutRects, PORTRAIT_SPLIT_MAX, PORTRAIT_SPLIT_MIN, PORTRAIT_TOP_FRACTION, Rect,
    compute_layout, compute_layout_with_split, portrait_fraction_from_pointer_y,
};
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep, SettingsTab};
use akort_gpui::v1;
use akort_gpui::views::onboarding::reset_onboarding_ui_state;
use akort_gpui::views::shell::{
    footer_update_pill, grouped_projects, open_update_settings, should_auto_enter_create_project,
};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, TestAppContext, px, size};

fn at(w: f32, h: f32) -> LayoutRects {
    compute_layout(w, h, false, false)
}

fn widths(l: &LayoutRects) -> (f32, f32, f32) {
    (l.rail.map_or(0.0, |r| r.w), l.coordinator.w, l.panel.w)
}

/// Landscape: rail + Coordinator + panel tile the window exactly, so no inspector column can exist.
fn assert_no_extra_columns(l: &LayoutRects) {
    let (rail, coordinator, panel) = widths(l);
    assert_eq!(rail + coordinator + panel, l.window.w, "{l:?}");
    assert_eq!(l.coordinator.x, rail);
    assert_eq!(l.panel.x, rail + coordinator);
    assert_eq!(l.panel.right(), l.window.w);
}

fn assert_landscape_bands(l: &LayoutRects) {
    assert_eq!(l.chrome, Rect::new(0.0, 0.0, l.window.w, 40.0));
    assert_eq!(l.coordinator.y, 40.0);
    assert_eq!(l.coordinator.h, l.window.h - 74.0);
    assert_eq!(l.jump_strip.h, 32.0);
    assert_eq!(l.jump_strip.y, l.coordinator.y);
    assert_eq!(l.panel_toolbar.h, 36.0);
    assert_eq!(l.panel_toolbar.y, l.panel.y);
    assert_eq!(l.status.h, 34.0);
    assert_eq!(l.status.bottom(), l.window.h);
    assert_eq!(l.composer.h, 72.0);
    assert!(l.splitter.is_none());
}

#[test]
fn narrow_and_tall_are_portrait_while_900_to_1279_stay_laptop() {
    let portrait = at(899.0, 900.0);
    assert_eq!(portrait.mode, LayoutMode::Portrait);
    assert!(portrait.rail.is_none());
    assert_eq!(portrait.chrome, Rect::new(0.0, 0.0, 899.0, 40.0));
    assert_eq!(PORTRAIT_TOP_FRACTION, 0.45);
    assert_eq!(portrait.panel, Rect::new(0.0, 40.0, 899.0, 365.0));
    assert_eq!(portrait.splitter, Some(Rect::new(0.0, 405.0, 899.0, 8.0)));
    assert_eq!(
        portrait.splitter_grip,
        Some(Rect::new(430.0, 408.0, 40.0, 2.0))
    );
    assert_eq!(portrait.coordinator, Rect::new(0.0, 413.0, 899.0, 459.0));
    assert_eq!(portrait.status, Rect::new(0.0, 872.0, 899.0, 28.0));
    assert_eq!(portrait.reading_column.w, 736.0);

    let narrow_landscape = at(899.0, 700.0);
    assert_eq!(narrow_landscape.mode, LayoutMode::Portrait);
    assert!(narrow_landscape.rail.is_none());

    let at_900 = at(900.0, 700.0);
    assert_eq!(at_900.mode, LayoutMode::Laptop);
    assert_eq!(widths(&at_900), (212.0, 516.0, 172.0));
    assert_no_extra_columns(&at_900);
    assert_landscape_bands(&at_900);

    let at_1279 = at(1279.0, 900.0);
    assert_eq!(at_1279.mode, LayoutMode::Laptop);
    assert_eq!(widths(&at_1279), (212.0, 516.0, 551.0));
    assert_no_extra_columns(&at_1279);
    assert_landscape_bands(&at_1279);
}

#[test]
fn w1280_canonical_laptop() {
    let l = at(1280.0, 900.0);
    assert_eq!(l.mode, LayoutMode::Laptop);
    assert_eq!(l.rail, Some(Rect::new(0.0, 40.0, 212.0, 860.0)));
    assert_eq!(l.coordinator, Rect::new(212.0, 40.0, 516.0, 826.0));
    assert_eq!(l.panel, Rect::new(728.0, 40.0, 552.0, 826.0));
    assert_eq!(l.status, Rect::new(212.0, 866.0, 1068.0, 34.0));
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn w1440_canonical_workspace_layout() {
    let l = at(1440.0, 900.0);
    assert_eq!(l.mode, LayoutMode::Laptop);
    assert_eq!(widths(&l), (212.0, 516.0, 712.0));
    assert_eq!(l.coordinator, Rect::new(212.0, 40.0, 516.0, 826.0));
    assert_eq!(l.panel, Rect::new(728.0, 40.0, 712.0, 826.0));
    assert_eq!(l.panel_body, Rect::new(728.0, 76.0, 712.0, 790.0));
    assert_eq!(l.composer, Rect::new(230.0, 778.0, 480.0, 72.0));
    assert_eq!(l.type_bump, 0.0);
    assert!(!l.folded);
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn w1440_sidebar_only_folds_when_explicitly_collapsed() {
    let expanded = compute_layout(1440.0, 900.0, false, false);
    assert!(!expanded.folded);
    assert_eq!(widths(&expanded), (212.0, 516.0, 712.0));
    assert_no_extra_columns(&expanded);

    let collapsed = compute_layout(1440.0, 900.0, true, false);
    assert!(collapsed.folded);
    assert_eq!(widths(&collapsed), (60.0, 512.0, 868.0));
    assert_no_extra_columns(&collapsed);
}

#[test]
fn w1440_management() {
    let l = compute_layout(1440.0, 900.0, false, true);
    assert_eq!(l.rail.map(|r| r.w), Some(236.0));
    assert_eq!(
        l.management_list,
        Some(Rect::new(236.0, 40.0, 280.0, 826.0))
    );
    assert_eq!(
        l.management_detail,
        Some(Rect::new(516.0, 40.0, 924.0, 826.0))
    );
}

#[test]
fn w1680_expanded_starts_the_interpolation() {
    let l = at(1680.0, 1050.0);
    assert_eq!(l.mode, LayoutMode::Expanded);
    assert_eq!(widths(&l), (240.0, 700.0, 740.0));
    assert_eq!(l.type_bump, 0.0);
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
    let l = at(2040.0, 1200.0);
    assert_eq!(widths(&l), (255.0, 740.0, 1045.0));
    let l = at(2399.0, 1350.0);
    assert_eq!(widths(&l), (270.0, 780.0, 1349.0));
}

#[test]
fn w2400_wide_caps_coordinator() {
    let l = at(2400.0, 1350.0);
    assert_eq!(l.mode, LayoutMode::Wide);
    assert_eq!(widths(&l), (270.0, 800.0, 1330.0));
    assert_eq!(l.type_bump, 1.0);
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn w2560_board_122_command_center() {
    let l = at(2560.0, 1440.0);
    assert_eq!(widths(&l), (270.0, 800.0, 1490.0));
    assert_eq!(l.panel.h, 1366.0);
    assert_eq!(l.composer.w, 704.0);
    assert_eq!(l.composer.x, 318.0);
    assert_eq!(l.reading_column.w, 736.0);
    assert_eq!(l.reading_column.x, 302.0);
    assert_eq!(l.type_bump, 1.0);
    let folded = compute_layout(2560.0, 1440.0, true, false);
    assert_eq!(widths(&folded), (60.0, 800.0, 1700.0));
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn portrait_1080x1920_board_201() {
    let l = at(1080.0, 1920.0);
    assert_eq!(l.mode, LayoutMode::Portrait);
    assert!(l.rail.is_none());
    let top = l.splitter.unwrap().y;
    let splitter = l.splitter.unwrap().h;
    let bottom = l.window.h - l.splitter.unwrap().bottom();
    assert_eq!((top, splitter, bottom), (864.0, 8.0, 1048.0));
    assert_eq!(l.splitter_grip, Some(Rect::new(520.0, 867.0, 40.0, 2.0)));
    assert_eq!(l.panel, Rect::new(0.0, 40.0, 1080.0, 824.0));
    assert_eq!(l.splitter, Some(Rect::new(0.0, 864.0, 1080.0, 8.0)));
    assert_eq!(l.coordinator, Rect::new(0.0, 872.0, 1080.0, 1020.0));
    assert_eq!(l.status, Rect::new(0.0, 1892.0, 1080.0, 28.0));
    assert_eq!(l.reading_column.x, 172.0);
    assert_eq!(l.reading_column.w, 736.0);
    assert_eq!(
        (l.composer.w, l.composer.h, l.composer_radius),
        (736.0, 104.0, 16.0)
    );
}

fn portrait_at(w: f32, h: f32, fraction: f32) -> LayoutRects {
    compute_layout_with_split(w, h, false, false, fraction)
}

#[test]
fn portrait_default_is_45_percent_top() {
    assert_eq!(PORTRAIT_TOP_FRACTION, 0.45);
    let l = at(899.0, 900.0);
    assert_eq!(l.mode, LayoutMode::Portrait);
    assert_eq!(l.splitter.unwrap().y, 405.0);
    assert_eq!(l, portrait_at(899.0, 900.0, PORTRAIT_TOP_FRACTION));
}

#[test]
fn portrait_fraction_clamps_strictly_to_quarter_through_three_quarters() {
    assert_eq!((PORTRAIT_SPLIT_MIN, PORTRAIT_SPLIT_MAX), (0.25, 0.75));
    let (min_y, max_y) = (480.0, 1440.0);
    for below in [-1.0, 0.0, 0.05, 0.2499] {
        assert_eq!(
            portrait_at(1080.0, 1920.0, below).splitter.unwrap().y,
            min_y
        );
    }
    for above in [0.7501, 0.95, 1.0, 5.0] {
        assert_eq!(
            portrait_at(1080.0, 1920.0, above).splitter.unwrap().y,
            max_y
        );
    }
    for (inside, y) in [(0.25, 480.0), (0.5, 960.0), (0.6, 1152.0), (0.75, 1440.0)] {
        assert_eq!(portrait_at(1080.0, 1920.0, inside).splitter.unwrap().y, y);
    }
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(
            portrait_at(1080.0, 1920.0, bad).splitter.unwrap().y,
            864.0,
            "{bad}"
        );
    }
    assert_eq!(portrait_at(899.0, 900.0, 0.0).splitter.unwrap().y, 225.0);
    assert_eq!(portrait_at(899.0, 900.0, 1.0).splitter.unwrap().y, 675.0);
}

#[test]
fn pointer_y_maps_to_splitter_origin_across_grab_offsets() {
    for (width, height, targets) in [
        (1080.0, 1920.0, [480.0, 864.0, 1000.0, 1440.0]),
        (899.0, 900.0, [225.0, 405.0, 500.0, 675.0]),
    ] {
        for grab_offset in [0.0, 1.0, 4.0, 7.0] {
            for target in targets {
                let fraction =
                    portrait_fraction_from_pointer_y(target + grab_offset, height, grab_offset);
                let l = portrait_at(width, height, fraction);
                assert_eq!(
                    l.splitter.unwrap().y,
                    target,
                    "h={height} grab={grab_offset}"
                );
                assert_eq!(l.panel.bottom(), target);
                assert_eq!(l.coordinator.y, target + 8.0);
            }
        }
    }
    let height = 1920.0;
    assert_eq!(
        portrait_fraction_from_pointer_y(-50.0, height, 4.0),
        PORTRAIT_SPLIT_MIN
    );
    assert_eq!(
        portrait_fraction_from_pointer_y(9000.0, height, 4.0),
        PORTRAIT_SPLIT_MAX
    );
    for (y, h, g) in [
        (f32::NAN, height, 0.0),
        (100.0, f32::NAN, 0.0),
        (100.0, height, f32::NAN),
        (100.0, 0.0, 0.0),
        (100.0, -5.0, 0.0),
    ] {
        assert_eq!(
            portrait_fraction_from_pointer_y(y, h, g),
            PORTRAIT_TOP_FRACTION
        );
    }
}

#[test]
fn portrait_minimum_320x321_has_nonnegative_bands_that_tile() {
    for fraction in [-1.0, 0.0, 0.25, 0.45, 0.75, 1.0, f32::NAN] {
        let l = portrait_at(320.0, 321.0, fraction);
        assert_eq!(l.mode, LayoutMode::Portrait);
        let splitter = l.splitter.unwrap();
        for (name, rect) in [
            ("chrome", l.chrome),
            ("panel", l.panel),
            ("splitter", splitter),
            ("coordinator", l.coordinator),
            ("status", l.status),
        ] {
            assert!(
                rect.w >= 0.0 && rect.h >= 0.0,
                "{name} {rect:?} @ {fraction}"
            );
            assert!(
                rect.y >= 0.0 && rect.bottom() <= 321.0,
                "{name} {rect:?} @ {fraction}"
            );
        }
        assert_eq!(l.chrome.h, 40.0);
        assert_eq!(splitter.h, 8.0);
        assert_eq!(l.status.h, 28.0);
        assert_eq!(l.panel.y, l.chrome.bottom());
        assert_eq!(splitter.y, l.panel.bottom());
        assert_eq!(l.coordinator.y, splitter.bottom());
        assert_eq!(l.status.y, l.coordinator.bottom());
        assert_eq!(l.status.bottom(), 321.0);
    }
}

#[test]
fn sidebar_collapse_is_reversible() {
    let base = at(1440.0, 900.0);
    let collapsed = compute_layout(1440.0, 900.0, true, false);
    assert_ne!(base, collapsed);
    assert!(collapsed.folded);
    let restored = compute_layout(1440.0, 900.0, false, false);
    assert_eq!(base, restored);
    assert!(!restored.folded);
}

#[test]
fn shell_source_has_no_atlas_beacon_or_shadow_fixtures() {
    let full = include_str!("../src/views/shell.rs");
    let prod = full.split("#[cfg(test)]").next().unwrap_or(full);
    for forbidden in [
        "shadow::atlas",
        "PROJECT_ATLAS",
        "PROJECT_BEACON",
        "MISSION_LIVE",
        "MISSION_SEARCH",
        "MISSION_IMPORT",
        "MISSION_USAGE",
        "\"Atlas\"",
        "\"Beacon\"",
        "Live courier tracking",
        "1.24M tok",
    ] {
        assert!(
            !prod.contains(forbidden),
            "production shell.rs must not contain fixture reference `{forbidden}`"
        );
    }
}

fn open_fresh_empty_root(
    cx: &mut TestAppContext,
) -> (
    gpui::Entity<DesktopSession>,
    gpui::Entity<RootView>,
    gpui::VisualTestContext,
) {
    reset_onboarding_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow connects");
    let scope = DeviceScope {
        environment_id: "env-fresh-test".to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-fresh".to_owned(),
    };
    let store = AkortStore::with_storage(
        connected.client.clone(),
        scope,
        Arc::new(MemoryDeviceStorage::new()),
    );
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, None, "Local", String::new(), false, cx);
        // Mark projects loaded as empty so this fresh-install test exercises 0 projects + 0 missions.
        s.projects_loaded = true;
        s
    });
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, root, vcx)
}

#[gpui::test]
fn fresh_empty_shell_auto_enters_create_project_onboarding_and_surfaces_real_projects(
    cx: &mut TestAppContext,
) {
    let (session, _root, mut vcx) = open_fresh_empty_root(cx);

    session.read_with(&vcx, |s, _| {
        assert!(s.is_fresh_empty_state());
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            "F847: fresh empty shell must auto-enter Onboarding(Project) without Atlas seed"
        );
        assert!(grouped_projects(s, false).is_empty());
    });

    // Reverse state: closing onboarding must stay closed and never re-trap the user.
    session.update(&mut vcx, |s, cx| s.open_management(None, cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert!(s.fresh_onboarding_dismissed);
        assert!(!should_auto_enter_create_project(s));
    });

    // Real projects appear dynamically in the rail without any Atlas/Beacon hardcoding.
    session.update(&mut vcx, |s, cx| {
        s.projects.push(v1::Project {
            r#ref: Some(v1::Ref {
                kind: "projects".to_owned(),
                id: "project-acme-core".to_owned(),
                revision: 1,
                environment_id: "env-fresh-test".to_owned(),
            }),
            name: "Acme Core".to_owned(),
            workspace_ref: None,
            created_at: None,
        });
        cx.notify();
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.is_fresh_empty_state());
        let groups = grouped_projects(s, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "project-acme-core");
        assert_eq!(groups[0].name, "Acme Core");
        assert!(groups[0].missions.is_empty());
    });
}

#[gpui::test]
fn footer_update_pill_reflects_live_phases_and_navigates_to_updates_settings(
    cx: &mut TestAppContext,
) {
    assert_eq!(footer_update_pill(None), None);
    let make_status = |phase: v1::UpdatePhase| v1::UpdateStatus {
        current_version: "1.0.0".to_owned(),
        phase: Some(phase as i32),
        available: Some(v1::UpdateCandidate {
            version: "1.1.0".to_owned(),
            ..Default::default()
        }),
        staged: Some(v1::UpdateCandidate {
            version: "1.1.0".to_owned(),
            ..Default::default()
        }),
        progress: Some(v1::UpdateProgress {
            downloaded_bytes: 50,
            total_bytes: 100,
        }),
        ..Default::default()
    };

    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Idle))),
        None
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Checking))),
        None
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Available)))
            .expect("available pill")
            .label,
        "Update v1.1.0"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Staging)))
            .expect("staging pill")
            .label,
        "Downloading 50%"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Staged)))
            .expect("staged pill")
            .label,
        "Update ready · v1.1.0"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Draining)))
            .expect("draining pill")
            .label,
        "Draining for update"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Applying)))
            .expect("applying pill")
            .label,
        "Restarting to update"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::RolledBack)))
            .expect("rolled back pill")
            .label,
        "Update rolled back"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Failed)))
            .expect("failed pill")
            .label,
        "Update failed"
    );

    let (session, _root, mut vcx) = open_fresh_empty_root(cx);
    session.update(&mut vcx, |s, cx| {
        Arc::make_mut(&mut s.snapshot).update_status =
            Some(Arc::new(make_status(v1::UpdatePhase::Staged)));
        open_update_settings(s, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.settings_open);
        assert_eq!(s.settings_tab, SettingsTab::General);
        assert_eq!(s.active_management, None);
    });
}

#[gpui::test]
fn idle_shell_has_zero_continuous_repaints_over_ten_seconds(cx: &mut TestAppContext) {
    let (session, root, mut vcx) = open_fresh_empty_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        Arc::make_mut(&mut s.snapshot).update_status = Some(Arc::new(v1::UpdateStatus {
            current_version: "1.0.0".to_owned(),
            phase: Some(v1::UpdatePhase::Staging as i32),
            progress: Some(v1::UpdateProgress {
                downloaded_bytes: 40,
                total_bytes: 100,
            }),
            ..Default::default()
        }));
        cx.notify();
    });
    vcx.run_until_parked();

    let settled_frames = root.read_with(&vcx, |r, _| r.render_count());
    assert!(settled_frames >= 1, "shell must render at least once");

    for _ in 0..20 {
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    let after_idle = root.read_with(&vcx, |r, _| r.render_count());
    assert_eq!(
        after_idle, settled_frames,
        "idle shell must emit zero continuous repaint frames over 10s"
    );

    // One explicit state mutation renders cleanly and then settles right back to 0 idle frames.
    session.update(&mut vcx, |s, cx| s.toggle_sidebar(cx));
    vcx.run_until_parked();
    let after_toggle = root.read_with(&vcx, |r, _| r.render_count());
    assert!(
        after_toggle > settled_frames,
        "deliberate state change must render"
    );
    for _ in 0..20 {
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    assert_eq!(
        root.read_with(&vcx, |r, _| r.render_count()),
        after_toggle,
        "shell must remain completely idle after state change settles"
    );
}
