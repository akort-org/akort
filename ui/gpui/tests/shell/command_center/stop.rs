//! Stop in the drawer: two clicks on unchanged work, and everything that takes the first one back.

use akort_client::shadow::atlas::MISSION_SEARCH;
use gpui::TestAppContext;

use super::*;

fn row() -> String {
    format!("cc-thread-{MISSION_SEARCH}")
}

fn open(cx: &mut TestAppContext) -> Center {
    let mut app = Center::open(cx);
    app.open_drawer();
    app
}

fn click_stop(app: &mut Center) {
    app.click_in_row(&row(), &format!("{}-stop", row()));
}

/// "Confirm stop" is wider than "Stop".
fn is_armed(app: &mut Center) -> bool {
    app.hover(&row());
    app.bounds(&format!("{}-stop", row())).size.width > px(70.0)
}

fn arm(app: &mut Center) {
    assert!(!is_armed(app));
    click_stop(app);
    assert!(is_armed(app));
}

fn stops(app: &Center) -> u64 {
    app.shadow().dispatch_count("stop_all")
}

/// Stops with two clicks; an earlier stray one would show in the count.
fn assert_first_stop(app: &mut Center) {
    arm(app);
    click_stop(app);
    app.wait(|s| {
        s.shadow
            .as_ref()
            .is_some_and(|s| s.dispatch_count("stop_all") > 0)
    });
    assert_eq!(stops(app), 1);
}

#[gpui::test]
fn stop_runs_on_the_second_click(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert_first_stop(&mut app);
}

#[gpui::test]
fn a_dialog_that_opened_and_closed_leaves_stop_disarmed(cx: &mut TestAppContext) {
    let mut app = open(cx);
    arm(&mut app);
    app.seed_prompt("dialog", v1::PromptSurface::Modal);
    assert!(app.shows("action-prompt-modal"));
    app.press("escape");
    assert!(!app.shows("action-prompt-modal") && app.drawer_open());
    assert_first_stop(&mut app);
}

#[gpui::test]
fn the_first_escape_disarms_stop_and_the_next_closes_the_drawer(cx: &mut TestAppContext) {
    let mut app = open(cx);
    arm(&mut app);
    app.press("escape");
    assert!(app.drawer_open() && !is_armed(&mut app));
    app.press("escape");
    assert!(!app.drawer_open() && app.composer_has_focus());
}

#[gpui::test]
fn a_thread_that_changed_between_the_clicks_is_not_stopped(cx: &mut TestAppContext) {
    let mut app = open(cx);
    arm(&mut app);
    let running = |s: &DesktopSession| {
        let counts = s.snapshot.missions[MISSION_SEARCH].counts;
        counts.expect("counted agents").running
    };
    let before = app.read(running);
    app.inject(ScenarioInput::CompleteChild {
        agent_id: "agent-sr-1".to_owned(),
    });
    app.wait(move |s| running(s) < before);
    click_stop(&mut app);
    assert!(app.drawer_open());
    assert_first_stop(&mut app);
}
