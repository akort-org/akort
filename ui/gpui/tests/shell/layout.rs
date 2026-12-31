//! How the window divides into the rail, chat, panel and bands.

use akort_gpui::layout::{
    LayoutMode, LayoutRects, PORTRAIT_SPLIT_MAX, PORTRAIT_SPLIT_MIN, PORTRAIT_TOP_FRACTION, Rect,
    compute_layout, compute_layout_with_split, portrait_fraction_from_pointer_y,
};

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
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let views = src.join("views");
    let mut dirs = vec![views.join("shell"), views.join("home")];
    let mut files = vec![src.join("../../kit/src/format.rs")];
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
        files.len() >= 10,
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
