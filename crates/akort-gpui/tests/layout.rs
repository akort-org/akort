use std::sync::Arc;
use std::time::Duration;

use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, connect,
};
use akort_gpui::RootView;
use akort_gpui::components;
use akort_gpui::layout::{
    LayoutMode, LayoutRects, PORTRAIT_SPLIT_MAX, PORTRAIT_SPLIT_MIN, PORTRAIT_TOP_FRACTION, Rect,
    compute_layout, compute_layout_with_split, portrait_fraction_from_pointer_y,
};
use akort_gpui::session::{
    DesktopSession, ManagementView, OnboardingStep, SettingsAnchor, SettingsPage,
};
use akort_gpui::theme;
use akort_gpui::v1;
use akort_gpui::views::onboarding::reset_onboarding_ui_state;
use akort_gpui::views::shell::{
    footer_update_pill, grouped_projects, open_update_settings, should_auto_enter_create_project,
};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    Animation, AnimationExt as _, AppContext as _, Context, IntoElement, ParentElement, Render,
    TestAppContext, Window, div, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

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
    assert_eq!(widths(&at_900), (232.0, 496.0, 172.0));
    assert_no_extra_columns(&at_900);
    assert_landscape_bands(&at_900);

    let at_1279 = at(1279.0, 900.0);
    assert_eq!(at_1279.mode, LayoutMode::Laptop);
    assert_eq!(widths(&at_1279), (232.0, 496.0, 551.0));
    assert_no_extra_columns(&at_1279);
    assert_landscape_bands(&at_1279);
}

#[test]
fn w1280_canonical_laptop() {
    let l = at(1280.0, 900.0);
    assert_eq!(l.mode, LayoutMode::Laptop);
    assert_eq!(l.rail, Some(Rect::new(0.0, 40.0, 232.0, 860.0)));
    assert_eq!(l.coordinator, Rect::new(232.0, 40.0, 496.0, 826.0));
    assert_eq!(l.panel, Rect::new(728.0, 40.0, 552.0, 826.0));
    assert_eq!(l.status, Rect::new(232.0, 866.0, 1048.0, 34.0));
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn w1440_canonical_workspace_layout() {
    let l = at(1440.0, 900.0);
    assert_eq!(l.mode, LayoutMode::Laptop);
    assert_eq!(widths(&l), (232.0, 496.0, 712.0));
    assert_eq!(l.coordinator, Rect::new(232.0, 40.0, 496.0, 826.0));
    assert_eq!(l.panel, Rect::new(728.0, 40.0, 712.0, 826.0));
    assert_eq!(l.panel_body, Rect::new(728.0, 76.0, 712.0, 790.0));
    assert_eq!(l.composer, Rect::new(250.0, 778.0, 460.0, 72.0));
    assert_eq!(l.type_bump, 0.0);
    assert!(!l.folded);
    assert_no_extra_columns(&l);
    assert_landscape_bands(&l);
}

#[test]
fn w1440_sidebar_only_folds_when_explicitly_collapsed() {
    let expanded = compute_layout(1440.0, 900.0, false, false);
    assert!(!expanded.folded);
    assert_eq!(widths(&expanded), (232.0, 496.0, 712.0));
    assert_no_extra_columns(&expanded);

    let collapsed = compute_layout(1440.0, 900.0, true, false);
    assert!(collapsed.folded);
    assert_eq!(widths(&collapsed), (60.0, 512.0, 868.0));
    assert_no_extra_columns(&collapsed);
}

#[test]
fn w1440_management() {
    let l = compute_layout(1440.0, 900.0, false, true);
    assert_eq!(l.rail.map(|r| r.w), Some(232.0));
    assert_eq!(
        l.management_list,
        Some(Rect::new(232.0, 40.0, 280.0, 826.0))
    );
    assert_eq!(
        l.management_detail,
        Some(Rect::new(512.0, 40.0, 928.0, 826.0))
    );
}

#[test]
fn rail_width_is_the_same_on_threads_and_full_pages() {
    for (w, h) in [
        (900.0, 700.0),
        (1280.0, 800.0),
        (1512.0, 960.0),
        (1680.0, 1050.0),
        (2040.0, 1200.0),
        (2560.0, 1440.0),
    ] {
        for collapsed in [false, true] {
            let thread = compute_layout(w, h, collapsed, false);
            let page = compute_layout(w, h, collapsed, true);
            assert_eq!(page.rail, thread.rail, "{w}x{h} collapsed={collapsed}");
            assert_eq!(page.status, thread.status);
            assert_eq!((page.folded, thread.folded), (collapsed, collapsed));
            let (rail, list, detail) = (
                page.rail.unwrap(),
                page.management_list.unwrap(),
                page.management_detail.unwrap(),
            );
            assert_eq!(rail.w + list.w + detail.w, w);
            assert_eq!((list.x, detail.x), (rail.right(), list.right()));
        }
    }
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
    let views = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
    let mut dirs = vec![views.join("shell"), views.join("home")];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).expect("read view module") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    for dir in ["shell/models", "shell/regions"] {
        assert!(
            files.iter().any(|path| path.starts_with(views.join(dir))),
            "no file read under {dir}"
        );
    }
    assert!(
        files.len() >= 9,
        "expected every shell module, got {files:?}"
    );
    for path in files {
        let full = std::fs::read_to_string(&path).expect("read view source");
        let prod = full.split("#[cfg(test)]").next().unwrap_or(&full);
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
                "production {} must not contain fixture reference `{forbidden}`",
                path.display()
            );
        }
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
        Arc::make_mut(&mut s.projects).push(v1::Project {
            r#ref: Some(v1::Ref {
                kind: "projects".to_owned(),
                id: "project-acme-core".to_owned(),
                revision: 1,
                environment_id: "env-fresh-test".to_owned(),
            }),
            name: "Acme Core".to_owned(),
            workspace_ref: None,
            created_at: None,
            settings: None,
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
        assert_eq!(s.settings_page, SettingsPage::App);
        assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("updates")));
        assert_eq!(s.active_management, None);
    });
}

struct ProjectsInterceptClient {
    inner: Arc<dyn AkortClient>,
    /// `None` makes the project list fail.
    rows: Arc<Mutex<Option<Vec<v1::Project>>>>,
}

macro_rules! forward_projects_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for ProjectsInterceptClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn list_projects(
                &self,
                _request: v1::ListProjectsRequest,
            ) -> Rpc<v1::ListProjectsResponse> {
                let rows = self.rows.lock().clone();
                Box::pin(async move {
                    let rows = rows.ok_or_else(|| {
                        akort_client::ClientError::Transport("host is asleep".to_owned())
                    })?;
                    Ok(v1::ListProjectsResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

forward_projects_client! {
    list_imports(ListImportsRequest) -> ListImportsResponse;
    list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
    list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse;
    list_transcript(ListTranscriptRequest) -> ListTranscriptResponse;
    list_markers(ListMarkersRequest) -> ListMarkersResponse;
    list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse;
    list_checks(ListChecksRequest) -> ListChecksResponse;
    list_todos(ListTodosRequest) -> ListTodosResponse;
    list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse;
    list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    send(SendRequest) -> Receipt;
    queue(QueueRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt;
    steer(SteerRequest) -> Receipt;
    answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt;
    ask_parent(AskParentRequest) -> Receipt;
    escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
    revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
    list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse;
    list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse;
    list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse;
    list_logs(ListLogsRequest) -> ListLogsResponse;
    spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt;
    stop_all(StopAllRequest) -> Receipt;
    resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt;
    resume_tree(ResumeTreeRequest) -> Receipt;
    set_watcher(SetWatcherRequest) -> Receipt;
    kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt;
    notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt;
    list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse;
    list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
    list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_delta(ListDeltaRequest) -> ListDeltaResponse;
    list_findings(ListFindingsRequest) -> ListFindingsResponse;
    list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
    list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse;
    list_contracts(ListContractsRequest) -> ListContractsResponse;
    list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
    get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection;
    get_scope(Target) -> LeadScope;
    check_scope_criteria(Target) -> ScopeCriteriaReport;
    edit_node(EditNodeRequest) -> Receipt;
    review_delta(ReviewDeltaRequest) -> Receipt;
    run_ready(RunReadyRequest) -> Receipt;
    grant_files(GrantFilesRequest) -> Receipt;
    release_files(ReleaseFilesRequest) -> Receipt;
    publish_contract(PublishContractRequest) -> Receipt;
    plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
    review_submit(ReviewSubmitRequest) -> Receipt;
    triage_finding(TriageFindingRequest) -> Receipt;
    update_finding(UpdateFindingRequest) -> Receipt;
    mark_done(MarkDoneRequest) -> Receipt;
    land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt;
    compact_plan(CompactPlanRequest) -> Receipt;
    update_scope(UpdateScopeRequest) -> Receipt;
    adopt_agent(AdoptAgentRequest) -> Receipt;
    attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate;
    approve_design(ApproveDesignRequest) -> Receipt;
    revise_design(ReviseDesignRequest) -> Receipt;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse;
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse;
    list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse;
    list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse;
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt;
    watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt;
    withdraw_merge(WithdrawMergeRequest) -> Receipt;
    reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt;
    list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
    list_models(ListModelsRequest) -> ListModelsResponse;
    list_pools(ListPoolsRequest) -> ListPoolsResponse;
    list_accounts(ListAccountsRequest) -> ListAccountsResponse;
    list_pins(ListPinsRequest) -> ListPinsResponse;
    list_quotas(ListQuotasRequest) -> ListQuotasResponse;
    list_usage(ListUsageRequest) -> ListUsageResponse;
    get_mission_roi_summary(Target) -> MissionRoiSummary;
    list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
    list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
    list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
    list_roles(ListRolesRequest) -> ListRolesResponse;
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
    register_harness(RegisterHarnessRequest) -> Receipt;
    discover_models(DiscoverModelsRequest) -> Receipt;
    connect_account(ConnectAccountRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt;
    failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt;
    set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt;
    set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
    set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt;
    deny_model(DenyModelRequest) -> Receipt;
    list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
    add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt;
    remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
    list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse;
    list_devices(ListDevicesRequest) -> ListDevicesResponse;
    list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
    list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    begin_pairing(BeginPairingRequest) -> Receipt;
    pair_device(PairDeviceRequest) -> Receipt;
    revoke_device(RevokeDeviceRequest) -> Receipt;
    link_environment(LinkEnvironmentRequest) -> Receipt;
    unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt;
    prepare_transfer(PrepareTransferRequest) -> Receipt;
    deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
    acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt;
    force_release(ForceReleaseRequest) -> Receipt;
    declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
    bind_tab(BindTabRequest) -> Receipt;
    unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
    revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
    get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt;
    apply_update(ApplyUpdateRequest) -> Receipt;
    cancel_update(CancelUpdateRequest) -> Receipt;
    set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

fn open_unloaded_root_with_projects(
    cx: &mut TestAppContext,
    rows: Vec<v1::Project>,
) -> (
    Arc<tokio::runtime::Runtime>,
    gpui::Entity<DesktopSession>,
    gpui::Entity<RootView>,
    gpui::VisualTestContext,
) {
    open_unloaded_root(cx, Arc::new(Mutex::new(Some(rows))))
}

fn open_unloaded_root(
    cx: &mut TestAppContext,
    rows: Arc<Mutex<Option<Vec<v1::Project>>>>,
) -> (
    Arc<tokio::runtime::Runtime>,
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
    let client: Arc<dyn AkortClient> = Arc::new(ProjectsInterceptClient {
        inner: connected.client.clone(),
        rows,
    });
    let scope = DeviceScope {
        environment_id: "env-fresh-test".to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-fresh".to_owned(),
    };
    let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
    cx.update(register_keybindings);
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, None, "Local", String::new(), false, cx));
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    (rt, session, root, vcx)
}

#[gpui::test]
fn f972_async_projects_load_with_existing_project_never_traps_dense_user_in_onboarding(
    cx: &mut TestAppContext,
) {
    let real_project = v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "project-acme".to_owned(),
            revision: 1,
            environment_id: "env-fresh-test".to_owned(),
        }),
        name: "Acme".to_owned(),
        workspace_ref: None,
        created_at: None,
        settings: None,
    };
    let (rt, session, _root, vcx) = open_unloaded_root_with_projects(cx, vec![real_project]);

    // Before async list_projects completes, RootView must NOT dump the user into Create Project.
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert_eq!(s.active_management, None);
        assert!(!should_auto_enter_create_project(s));
    });

    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    // After async list_projects resolves with a real project and 0 threads, active_management stays None.
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded);
        assert_eq!(s.projects.len(), 1);
        assert!(s.snapshot.missions.is_empty());
        assert_eq!(
            s.active_management, None,
            "Dense-mode user with real projects and 0 threads must never be pushed into Create Project"
        );
        let groups = grouped_projects(s, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Acme");
    });
}

#[gpui::test]
fn home_says_why_projects_did_not_load_and_retries(cx: &mut TestAppContext) {
    let rows = Arc::new(Mutex::new(None));
    let (rt, session, _root, mut vcx) = open_unloaded_root(cx, rows.clone());
    let settle = |vcx: &mut gpui::VisualTestContext| {
        for _ in 0..16 {
            rt.block_on(tokio::task::yield_now());
            vcx.run_until_parked();
        }
    };
    assert!(vcx.debug_bounds("home-projects-retry").is_none());
    settle(&mut vcx);
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert!(
            s.projects_error
                .as_ref()
                .is_some_and(|e| e.contains("asleep"))
        );
    });
    let retry = vcx
        .debug_bounds("home-projects-retry")
        .expect("Home offers a retry");

    *rows.lock() = Some(vec![v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "proj-acme".to_owned(),
            revision: 1,
            environment_id: "env-fresh-test".to_owned(),
        }),
        name: "Acme".to_owned(),
        ..Default::default()
    }]);
    vcx.simulate_click(retry.center(), gpui::Modifiers::default());
    assert_eq!(
        session.read_with(&vcx, |s, _| s.projects_error.clone()),
        None
    );
    settle(&mut vcx);
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded && s.projects.len() == 1);
    });
    assert!(vcx.debug_bounds("home-start-thread").is_some());
    assert!(vcx.debug_bounds("home-projects-error").is_none());
}

#[gpui::test]
fn f972_async_projects_load_with_zero_projects_auto_enters_onboarding_once(
    cx: &mut TestAppContext,
) {
    let (rt, session, _root, mut vcx) = open_unloaded_root_with_projects(cx, vec![]);

    // Before list_projects resolves, onboarding waits for projects_loaded.
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert_eq!(s.active_management, None);
    });

    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    // Once list_projects resolves empty (0 projects + 0 missions), RootView auto-enters Onboarding(Project).
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded);
        assert!(s.projects.is_empty());
        assert!(s.snapshot.missions.is_empty());
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Project))
        );
    });

    // After dismissal, subsequent refreshes/notifications must NEVER re-open onboarding.
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        s.refresh_projects(cx);
    });
    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert!(s.fresh_onboarding_dismissed);
    });
}

struct LoopingFrameControl {
    renders: u64,
}

impl Render for LoopingFrameControl {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.renders = self.renders.saturating_add(1);
        div().child(div().with_animation(
            "neg-ctrl-frame-loop",
            Animation::new(Duration::from_millis(400)).repeat(),
            |el, _| el,
        ))
    }
}

struct LoopingSteppedControl {
    renders: u64,
}

impl Render for LoopingSteppedControl {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.renders = self.renders.saturating_add(1);
        div().child(components::running_icon(
            "neg-ctrl-stepped-spinner",
            12.0,
            theme::RUNNING_DOT,
        ))
    }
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
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "idle shell must schedule zero animation / next-frame callbacks"
        );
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
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "settled shell must schedule zero animation / next-frame callbacks"
        );
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    assert_eq!(
        root.read_with(&vcx, |r, _| r.render_count()),
        after_toggle,
        "shell must remain completely idle after state change settles"
    );

    // Negative control 1: unthrottled repeating with_animation schedules next-frame callbacks caught by simulate_next_frame().
    let (frame_loop, frame_vcx) = cx.add_window_view(|_, _| LoopingFrameControl { renders: 0 });
    let mut frame_vcx = frame_vcx.clone();
    frame_vcx.run_until_parked();
    let initial_frame_renders = frame_loop.read_with(&frame_vcx, |v, _| v.renders);
    let mut detected_callbacks = 0usize;
    for _ in 0..3 {
        detected_callbacks += frame_vcx.update(|window, cx| window.simulate_next_frame(cx));
        frame_vcx.run_until_parked();
    }
    assert!(
        detected_callbacks > 0,
        "negative control: simulate_next_frame must detect per-frame looping animation callbacks"
    );
    assert!(
        frame_loop.read_with(&frame_vcx, |v, _| v.renders) > initial_frame_renders,
        "negative control: per-frame looping animation must advance render count"
    );

    // Negative control 2: timer-driven stepped spinner (running_icon) is caught by advance_clock().
    let (stepped, stepped_vcx) = cx.add_window_view(|_, _| LoopingSteppedControl { renders: 0 });
    let stepped_vcx = stepped_vcx.clone();
    stepped_vcx.run_until_parked();
    let initial_stepped_renders = stepped.read_with(&stepped_vcx, |v, _| v.renders);
    for _ in 0..4 {
        stepped_vcx
            .executor()
            .advance_clock(Duration::from_millis(100));
        stepped_vcx.run_until_parked();
    }
    assert!(
        stepped.read_with(&stepped_vcx, |v, _| v.renders) > initial_stepped_renders,
        "negative control: stepped timer-driven spinner must advance render count"
    );
}
