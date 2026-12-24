use super::chrome::ONBOARDING_STEPS;
use super::*;
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};

fn test_layout(w: f32, h: f32, rail_w: Option<f32>) -> LayoutRects {
    LayoutRects {
        mode: LayoutMode::Laptop,
        window: Rect::new(0.0, 0.0, w, h),
        chrome: Rect::new(0.0, 0.0, w, 40.0),
        rail: rail_w.map(|rw| Rect::new(0.0, 40.0, rw, h - 74.0)),
        folded: false,
        coordinator: Rect::default(),
        jump_strip: Rect::default(),
        reading_column: Rect::default(),
        composer: Rect::default(),
        panel: Rect::default(),
        panel_toolbar: Rect::default(),
        panel_body: Rect::default(),
        status: Rect::new(0.0, h - 34.0, w, 34.0),
        splitter: None,
        splitter_grip: None,
        management_list: None,
        management_detail: None,
        type_bump: 0.0,
        composer_radius: 10.0,
    }
}

#[test]
fn onboarding_steps_copy_is_clean_and_jargon_free() {
    assert_eq!(ONBOARDING_STEPS.len(), 4);
    assert_eq!(ONBOARDING_STEPS[0].label, "Accounts");
    assert_eq!(ONBOARDING_STEPS[1].label, "Workspaces");
    assert_eq!(ONBOARDING_STEPS[2].label, "Workflow");
    assert_eq!(ONBOARDING_STEPS[3].label, "Start");

    let banned = [
        "demo seed",
        "fresh state",
        "stage track",
        "guided",
        "dense",
        "launch 4",
        "mission",
        "shift+enter",
        "snooze",
        "settled",
        "schedules",
        "unsettle",
        "barrier armed",
        "hand-up",
        "origin wal",
    ];
    let joined = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    for term in banned {
        assert!(!joined.contains(term), "banned term `{term}` found in copy");
    }
}

#[test]
fn the_card_keeps_its_height_where_it_fits_and_never_leaves_the_window() {
    let of = |w, h, rail| onboarding_stage_geometry(&test_layout(w, h, rail));
    for wide in [of(1512.0, 960.0, None), of(2560.0, 1440.0, Some(270.0))] {
        assert_eq!(wide.card_h, 680.0);
        assert!(!wide.narrow && !wide.compact);
    }
    // 40 and 34 px of bars, 56 px of top bar and 20 px of space above and below.
    let laptop = of(1280.0, 720.0, None);
    assert_eq!(laptop.card_h, 720.0 - 74.0 - 56.0 - 40.0);
    assert!(!laptop.narrow && laptop.compact);

    let narrow = of(760.0, 720.0, None);
    assert!(narrow.narrow);
    assert_eq!(narrow.card_h, 720.0 - 74.0 - 56.0);
    assert!(!of(761.0, 720.0, None).narrow);
}
