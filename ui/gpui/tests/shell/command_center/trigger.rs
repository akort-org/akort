//! The trigger in the header, its shortcut, and the page's segments beside it.

use std::sync::Arc;

use akort_client::shadow::atlas::AGENT_CLIENT;
use akort_client::{StoreSnapshot, v1};
use akort_gpui::session::{
    CommandCenterView, DesktopSession, ManagementView, OnboardingStep, SettingsPage, WindowKey,
};
use akort_gpui::views::command_center::trigger_width;
use akort_gpui::views::popout::PopoutView;
use akort_gpui::views::shell::layout_for;
use akort_ui_session::command_center::pulse::pulse;
use gpui::{
    Context, KeyDownEvent, Keystroke, ScrollDelta, ScrollEvent, TestAppContext, point, px, size,
};

use super::*;

const SEGMENTS: [&str; 5] = ["idle", "needs", "failures", "working", "headline"];

fn put_download(snapshot: &mut StoreSnapshot) {
    snapshot.update_status = Some(Arc::new(v1::UpdateStatus {
        phase: Some(v1::UpdatePhase::Staging as i32),
        ..Default::default()
    }));
}

type State = (
    &'static str,
    fn(&mut StoreSnapshot),
    &'static [&'static str],
);

/// What the trigger can show in a header of at least 1200 px.
const STATES: [State; 7] = [
    ("idle", |_| {}, &["idle"]),
    ("working", |s| put_running_threads(s, 3), &["working"]),
    ("needs you", |s| put_questions(s, 2), &["needs"]),
    ("failed", |s| put_failures(s, 1), &["failures"]),
    (
        "needs you and working",
        |s| {
            put_questions(s, 2);
            put_running_threads(s, 3);
        },
        &["needs", "working"],
    ),
    (
        "all three",
        |s| {
            put_questions(s, 120);
            put_failures(s, 1);
            put_running_threads(s, 3);
        },
        &["needs", "failures", "working"],
    ),
    (
        "a job",
        |s| {
            put_questions(s, 2);
            put_download(s);
        },
        &["needs", "working", "headline"],
    ),
];

fn show(app: &mut Center, state: fn(&mut StoreSnapshot)) {
    app.edit(|snapshot| {
        quiet(snapshot);
        state(snapshot);
    });
}

#[gpui::test]
fn each_state_draws_its_segments_and_no_other(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    for (name, state, expected) in STATES {
        show(&mut app, state);
        let drawn = SEGMENTS.map(|segment| app.shows(&format!("cc-trigger-{segment}")));
        let expected = SEGMENTS.map(|segment| expected.contains(&segment));
        assert_eq!(drawn, expected, "{name}: {SEGMENTS:?}");
    }
}

#[gpui::test]
fn a_header_below_1200_px_names_no_job(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    show(&mut app, put_download);
    assert!(app.shows("cc-trigger-headline"));
    app.resize(1300.0, 960.0);
    assert!(app.shows("cc-trigger-working") && !app.shows("cc-trigger-headline"));
}

#[gpui::test]
fn the_drawn_width_is_trigger_width_and_holds_every_segment(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    for (width, height, bump) in [(1512.0, 960.0, 0.0), (2560.0, 1440.0, 1.0)] {
        app.resize(width, height);
        for (name, state, shown) in STATES {
            show(&mut app, state);
            let expected = app.read(|s| {
                let layout = layout_for(s, width, height);
                assert_eq!(layout.type_bump, bump);
                let header_w = layout.chrome.w - layout.rail.map_or(0.0, |rail| rail.right());
                trigger_width(&pulse(s), header_w, bump)
            });
            let trigger = app.bounds("cc-trigger");
            assert_eq!(f32::from(trigger.size.width), expected, "{name} at {bump}");
            for segment in shown {
                let segment = app.bounds(&format!("cc-trigger-{segment}"));
                assert!(
                    segment.left() >= trigger.left() && segment.right() <= trigger.right(),
                    "{name} at {bump}: {segment:?} in {trigger:?}"
                );
            }
        }
    }
}

#[gpui::test]
fn the_pause_menu_lines_up_with_its_button_in_every_state(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    for (name, state, _) in STATES {
        show(&mut app, state);
        app.click("pause-tree-chevron");
        let (button, menu) = (app.bounds("chrome-pause"), app.bounds("thread-menu"));
        assert_eq!(menu.right(), button.right(), "{name}");
        app.press("escape");
        assert!(!app.shows("thread-menu"));
    }
}

#[gpui::test]
fn the_open_pause_menu_follows_its_button_when_the_trigger_grows(cx: &mut TestAppContext) {
    let mut app = Center::open_quiet(cx);
    app.click("pause-tree-chevron");
    let before = app.bounds("thread-menu").right();
    app.edit(|snapshot| put_failures(snapshot, 120));
    let (button, menu) = (app.bounds("chrome-pause"), app.bounds("thread-menu"));
    assert!(menu.right() < before, "the button moved left");
    assert_eq!(menu.right(), button.right());
}

type Open = fn(&mut DesktopSession, &mut Context<DesktopSession>);

#[gpui::test]
fn threads_settings_docs_and_schedules_all_have_the_trigger_in_one_place(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    let place = app.bounds("cc-trigger");
    let surface = |app: &Center| app.read(|s| (s.settings_open, s.visible_management()));
    assert_eq!(surface(&app), (false, None), "the thread");
    let pages: [(&str, Open, _); 4] = [
        (
            "Settings",
            |s, cx| s.open_settings(SettingsPage::App, cx),
            (true, None),
        ),
        (
            "Docs",
            |s, cx| s.open_management(Some(ManagementView::Docs), cx),
            (false, Some(ManagementView::Docs)),
        ),
        (
            "Schedules",
            |s, cx| s.open_schedules(cx),
            (false, Some(ManagementView::Schedules)),
        ),
        (
            "the thread",
            |s, cx| s.open_management(None, cx),
            (false, None),
        ),
    ];
    for (name, open, expected) in pages {
        app.act(open);
        assert_eq!(surface(&app), expected, "{name} is open");
        assert_eq!(app.bounds("cc-trigger").right(), place.right(), "{name}");
        app.click("cc-trigger");
        assert!(app.drawer_open(), "{name}");
        app.press("escape");
        assert!(!app.drawer_open(), "{name}");
    }
}

#[gpui::test]
fn onboarding_has_no_trigger_and_ignores_the_shortcut(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    let setup = Some(ManagementView::Onboarding(OnboardingStep::Launch));
    app.act(|s, cx| s.open_management(setup, cx));
    assert!(!app.shows("cc-trigger"));
    app.press("ctrl-shift-a");
    assert!(!app.drawer_open());
    assert_eq!(app.read(|s| s.visible_management()), setup);
}

#[gpui::test]
fn a_pop_out_has_no_trigger_and_ignores_the_shortcut(cx: &mut TestAppContext) {
    let app = Center::open(cx);
    let key = WindowKey::tree(app.read(|s| s.active_mission_id.clone()));
    let session = app.session.clone();
    let window = cx.open_window(size(px(1100.0), px(820.0)), |window, cx| {
        PopoutView::new(session, key, window, cx)
    });
    let mut popout = VisualTestContext::from_window(window.into(), cx);
    popout.run_until_parked();
    assert_eq!(popout.debug_bounds("cc-trigger"), None);
    let window_id = popout.update(|window, _| window.window_handle().window_id());
    app.session.update(&mut popout, |s, cx| {
        let agent = AGENT_CLIENT.to_owned();
        s.open_context_menu_in_window(agent, (100.0, 100.0), Some(window_id), cx);
    });
    popout.run_until_parked();
    assert!(app.read(|s| s.context_menu.is_some()));
    popout.simulate_keystrokes("escape");
    assert!(app.read(|s| s.context_menu.is_none()), "keys arrive there");
    popout.simulate_keystrokes("ctrl-shift-a");
    popout.run_until_parked();
    assert!(!app.drawer_open());
    assert_eq!(popout.debug_bounds("cc-drawer"), None);
}

#[gpui::test]
fn a_held_shortcut_toggles_once(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    for is_held in [false, true, true] {
        app.vcx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-shift-a").expect("a chord"),
            is_held,
            prefer_character_input: false,
        });
        app.vcx.run_until_parked();
        assert!(app.drawer_open(), "held: {is_held}");
    }
}

#[gpui::test]
fn the_shortcut_leaves_the_page_for_the_thread(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.act(|s, cx| s.open_home(cx));
    app.press("ctrl-shift-a");
    assert_eq!(app.read(|s| s.visible_management()), None);
    assert!(!app.drawer_open());
}

#[gpui::test]
fn on_the_page_a_click_selects_overview_and_opens_no_drawer(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.act(|s, cx| s.open_command_center(CommandCenterView::Recent, cx));
    assert_eq!(app.read(|s| s.center.view), CommandCenterView::Recent);
    app.click("cc-trigger");
    assert_eq!(app.read(|s| s.center.view), CommandCenterView::Overview);
    assert!(!app.drawer_open());
}

#[gpui::test]
fn on_the_page_a_click_scrolls_overview_up(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(1200.0, 500.0);
    app.act(|s, cx| s.open_command_center(CommandCenterView::Overview, cx));
    let top = app.bounds("home-composer-field");
    app.vcx.simulate_event(ScrollEvent {
        position: top.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
    assert!(app.bounds("home-composer-field").top() < top.top());
    app.click("cc-trigger");
    assert_eq!(app.bounds("home-composer-field").top(), top.top());
}

#[gpui::test]
fn at_320_px_every_selected_segment_is_inside_a_strip_beside_the_trigger(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(320.0, 640.0);
    for (view, segment) in [
        (CommandCenterView::Recent, "cc-seg-recent"),
        (CommandCenterView::Ongoing, "cc-seg-ongoing"),
        (CommandCenterView::NeedsYou, "cc-seg-needs-you"),
        (CommandCenterView::Overview, "cc-seg-overview"),
    ] {
        app.act(|s, cx| s.open_command_center(view, cx));
        assert_eq!(app.read(|s| s.center.view), view);
        let strip = app.bounds("chrome-page-segments");
        let (trigger, segment) = (app.bounds("cc-trigger"), app.bounds(segment));
        assert!(strip.left() >= px(0.0) && strip.right() <= trigger.left());
        assert!(trigger.right() <= px(320.0), "{trigger:?}");
        assert!(
            segment.left() >= strip.left() && segment.right() <= strip.right(),
            "{view:?}: {segment:?} in {strip:?}"
        );
    }
}

#[gpui::test]
fn growing_the_trigger_count_does_not_scroll_the_segments_back(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(320.0, 640.0);
    app.edit(|snapshot| {
        quiet(snapshot);
        put_questions(snapshot, 9);
    });
    app.act(|s, cx| s.open_command_center(CommandCenterView::Recent, cx));
    let strip = app.bounds("chrome-page-segments");
    let before_scroll = app.bounds("cc-seg-overview").left();
    app.vcx.simulate_event(ScrollEvent {
        position: strip.center(),
        delta: ScrollDelta::Pixels(point(px(200.0), px(0.0))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
    let scrolled_left = app.bounds("cc-seg-overview").left();
    assert!(
        scrolled_left > before_scroll,
        "strip scrolled left toward Overview"
    );

    let trigger_before = app.bounds("cc-trigger").size.width;
    app.edit(|snapshot| {
        quiet(snapshot);
        put_questions(snapshot, 10);
    });
    assert!(
        app.bounds("cc-trigger").size.width > trigger_before,
        "count grew from 9 to 10"
    );
    assert_eq!(
        app.bounds("cc-seg-overview").left(),
        scrolled_left,
        "trigger widening must not jump the strip back to Recent"
    );

    app.resize(300.0, 640.0);
    let narrow_strip = app.bounds("chrome-page-segments");
    let recent = app.bounds("cc-seg-recent");
    assert!(
        recent.left() >= narrow_strip.left() && recent.right() <= narrow_strip.right(),
        "narrowing the window still brings the selected segment into view"
    );
}

/// At 430 px the title and Home appear and take room from the strip, although the window has grown.
#[gpui::test]
fn widening_the_window_past_a_breakpoint_keeps_the_selected_segment_in_view(
    cx: &mut TestAppContext,
) {
    let mut app = Center::open(cx);
    app.edit(quiet);
    app.resize(429.0, 900.0);
    app.act(|s, cx| s.open_command_center(CommandCenterView::Recent, cx));
    let narrow = app.bounds("chrome-page-segments").size.width;
    app.resize(430.0, 900.0);
    let strip = app.bounds("chrome-page-segments");
    let recent = app.bounds("cc-seg-recent");
    assert!(strip.size.width < narrow, "the strip has less room");
    assert!(
        recent.left() >= strip.left() && recent.right() <= strip.right(),
        "Recent at {recent:?} is outside {strip:?}"
    );
}
