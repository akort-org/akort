//! Stop in the drawer: two clicks, and everything that takes the first one back.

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
fn shows_confirm(app: &mut Center) -> bool {
    app.bounds(&format!("{}-stop", row())).size.width > px(70.0)
}

fn is_armed(app: &mut Center) -> bool {
    app.hover(&row());
    shows_confirm(app)
}

/// The first click, which sends nothing.
fn arm(app: &mut Center) {
    assert!(!is_armed(app));
    let (pending, sent) = (app.pending(), stops(app));
    click_stop(app);
    assert!(is_armed(app));
    assert_eq!((app.pending(), stops(app)), (pending, sent), "only armed");
}

fn stops(app: &Center) -> u64 {
    app.shadow().dispatch_count("stop_all")
}

/// Stops with two clicks, of which the second sends the first `stop_all` there is.
fn assert_first_stop(app: &mut Center) {
    assert_eq!(stops(app), 0);
    arm(app);
    let pending = app.pending();
    click_stop(app);
    assert_eq!(app.pending(), pending + 1, "the second click sends it");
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
    let pending = app.pending();
    app.press("escape");
    assert!(app.drawer_open() && !is_armed(&mut app));
    assert_eq!((app.pending(), stops(&app)), (pending, 0));
    app.press("escape");
    assert!(!app.drawer_open() && app.composer_has_focus());
}

#[gpui::test]
fn an_agent_that_finished_between_the_clicks_does_not_hold_up_stop(cx: &mut TestAppContext) {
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
    assert!(is_armed(&mut app));
    click_stop(&mut app);
    app.wait(|s| {
        let shadow = s.shadow.as_ref();
        shadow.is_some_and(|s| s.dispatch_count("stop_all") > 0)
    });
    assert_eq!(stops(&app), 1);
}

/// Highlights the only thread there is, in `phase`, with the pointer elsewhere.
fn highlight_in(phase: v1::PausePhase, cx: &mut TestAppContext) -> Center {
    let mut app = Center::open(cx);
    app.edit(|snapshot| {
        let mut mission = snapshot.missions[MISSION_SEARCH].clone();
        quiet(snapshot);
        mission.pause_phase = Some(phase as i32);
        Arc::make_mut(&mut snapshot.missions).insert(MISSION_SEARCH.to_owned(), mission);
    });
    app.open_drawer();
    let stop = format!("{}-stop", row());
    assert!(!app.shows(&stop));
    app.press("j");
    assert!(app.shows(&stop), "a highlighted row shows its buttons");
    app
}

#[gpui::test]
fn ctrl_enter_neither_sends_nor_arms_a_stop_that_is_the_only_action(cx: &mut TestAppContext) {
    let mut app = highlight_in(v1::PausePhase::Resuming, cx);
    for other in ["pause", "resume"] {
        assert!(!app.shows(&format!("{}-{other}", row())));
    }
    let pending = app.pending();
    for _ in 0..2 {
        app.press("ctrl-enter");
        assert_eq!((app.pending(), stops(&app)), (pending, 0));
        assert!(!shows_confirm(&mut app));
    }
}

#[gpui::test]
fn ctrl_enter_on_a_running_thread_pauses_it_and_leaves_stop_alone(cx: &mut TestAppContext) {
    let mut app = highlight_in(v1::PausePhase::Live, cx);
    app.press("ctrl-enter");
    assert!(!shows_confirm(&mut app));
    app.wait(|s| {
        let shadow = s.shadow.as_ref();
        shadow.is_some_and(|s| s.dispatch_count("pause_tree") == 1)
    });
    assert_eq!(stops(&app), 0);
}
