use std::sync::Arc;

use gpui::{Keystroke, OperatingSystem, TestAppContext};

use super::*;
use crate::v1;
use akort_ui_session::command_center::{EventClass, EventKey, Severity};
use akort_ui_session::test_support::test_session;

fn press(keys: &str) -> Option<Command> {
    let os = if cfg!(target_os = "macos") {
        OperatingSystem::Mac
    } else {
        OperatingSystem::Linux
    };
    command_of(&KeyDownEvent {
        keystroke: Keystroke::parse_with_os(keys, os).expect("a valid keystroke"),
        is_held: false,
        prefer_character_input: false,
    })
}

fn thread(id: &str) -> RowKey {
    RowKey::Ongoing(OngoingKey::Thread(id.to_owned()))
}

fn device(id: u64) -> RowKey {
    RowKey::Event(EventKey::Device(id))
}

fn drawn(keys: &[RowKey]) -> Vec<DrawnRow> {
    let rows = keys.iter().cloned().enumerate();
    rows.map(|(at, key)| DrawnRow {
        key,
        child: at + 1,
        offer: None,
    })
    .collect()
}

fn folded(ids: &[u64]) -> RecentItem {
    RecentItem {
        keys: ids.iter().copied().map(EventKey::Device).collect(),
        at_ms: 1_000,
        severity: Severity::Error,
        class: EventClass::Failure,
        title: "Import failed".to_owned(),
        detail: None,
        times: 1,
        project: None,
        jump: None,
        action: None,
        unread: true,
    }
}

fn open(cx: &mut TestAppContext) -> (Entity<DesktopSession>, Entity<CenterUi>) {
    let session = test_session(cx, true);
    let ui = cx.update(|cx| CenterUi::open(&session, WindowLayers::default(), cx));
    session.update(cx, |session, cx| session.toggle_command_center(cx));
    cx.run_until_parked();
    (session, ui)
}

/// Publishes the threads `a` and `b`, both at `revision`.
fn put_threads(session: &Entity<DesktopSession>, revision: u64, cx: &mut TestAppContext) {
    let mission = v1::Mission {
        r#ref: Some(v1::Ref {
            revision,
            ..Default::default()
        }),
        ..Default::default()
    };
    session.update(cx, |session, cx| {
        session.detach_store_feed();
        let edit = |snapshot: &mut akort_client::StoreSnapshot| {
            let missions = Arc::make_mut(&mut snapshot.missions);
            missions.extend(["a", "b"].map(|id| (id.to_owned(), mission.clone())));
        };
        session.publish_edit_for_test(edit, cx);
    });
    cx.run_until_parked();
}

fn open_threads(cx: &mut TestAppContext) -> (Entity<DesktopSession>, Entity<CenterUi>) {
    let (session, ui) = open(cx);
    put_threads(&session, 7, cx);
    (session, ui)
}

#[test]
fn keys_map_to_commands_only_with_the_right_modifiers() {
    assert_eq!(press("j"), Some(Command::Step(1)));
    assert_eq!(press("down"), Some(Command::Step(1)));
    assert_eq!(press("k"), Some(Command::Step(-1)));
    assert_eq!(press("up"), Some(Command::Step(-1)));
    assert_eq!(press("enter"), Some(Command::Open));
    assert_eq!(press("delete"), Some(Command::Dismiss));
    assert_eq!(press("secondary-enter"), Some(Command::RunPrimary));
    assert_eq!(press("secondary-shift-enter"), None);
    assert_eq!(press("shift-enter"), None);
    assert_eq!(press("secondary-j"), None);
    assert_eq!(press("x"), None);
}

#[test]
fn steps_stop_at_both_ends() {
    assert_eq!(step_from(None, 1, 3), Some(0));
    assert_eq!(step_from(None, -1, 3), Some(2));
    assert_eq!(step_from(Some(2), 1, 3), Some(2));
    assert_eq!(step_from(Some(0), -1, 3), Some(0));
    assert_eq!(step_from(None, 1, 0), None);
}

#[test]
fn nothing_that_stops_or_cancels_is_a_primary_action() {
    let id = || "a".to_owned();
    for action in [
        Action::Stop(id()),
        Action::CancelImport(id()),
        Action::CancelUpdate,
    ] {
        assert_eq!(Offer::run(Some(&action)), None, "{action:?}");
    }
    for action in [Action::Pause(id()), Action::ResumeRecovery(id())] {
        assert_eq!(Offer::run(Some(&action)), Some(Offer::Run(action.clone())));
    }
}

#[gpui::test]
fn a_changed_offer_takes_the_confirmation_away_and_keeps_the_highlight(cx: &mut TestAppContext) {
    let (_session, ui) = open(cx);
    let row = |action: Action| {
        vec![DrawnRow {
            key: thread("a"),
            child: 1,
            offer: Some(Offer::Run(action)),
        }]
    };
    let (pause, resume) = (
        Action::Pause("a".to_owned()),
        Action::Resume("a".to_owned()),
    );
    ui.update(cx, |ui, cx| {
        ui.set_drawn(row(pause.clone()), &[]);
        ui.step(1, cx);
        ui.set_drawn(row(pause.clone()), &[]);
        assert_eq!(ui.confirmed, Some(Offer::Run(pause.clone())));

        ui.set_drawn(row(resume.clone()), &[]);
        assert_eq!((&ui.highlight, &ui.confirmed), (&Some(thread("a")), &None));
        ui.set_drawn(row(pause), &[]);
        assert_eq!(
            ui.confirmed, None,
            "the first offer coming back confirms nothing"
        );

        ui.set_drawn(row(resume.clone()), &[]);
        ui.step(1, cx);
        assert_eq!(ui.confirmed, Some(Offer::Run(resume)));
    });
}

#[gpui::test]
fn stop_is_disarmed_when_its_row_leaves(cx: &mut TestAppContext) {
    let (_session, ui) = open_threads(cx);
    ui.update(cx, |ui, cx| {
        ui.set_drawn(drawn(&[thread("a"), thread("b")]), &[]);
        assert_eq!(ui.click_stop("a", cx), None, "the first click only arms");
        ui.set_drawn(drawn(&[thread("a")]), &[]);
        assert!(ui.arming.is_stop_shown("a"));
        ui.set_drawn(drawn(&[thread("b")]), &[]);
        assert_eq!(ui.arming.shown(), None);
    });
}

#[gpui::test]
fn stop_is_disarmed_under_a_layer_and_when_the_drawer_closes(cx: &mut TestAppContext) {
    let (session, ui) = open_threads(cx);
    let arm = |cx: &mut TestAppContext| {
        ui.update(cx, |ui, cx| {
            ui.set_drawn(drawn(&[thread("a")]), &[]);
            ui.click_stop("a", cx);
            assert!(ui.arming.is_stop_shown("a"));
        });
        cx.run_until_parked();
    };
    let is_armed = |cx: &mut TestAppContext| ui.read_with(cx, |ui, _| ui.arming.shown().is_some());
    arm(cx);
    assert!(is_armed(cx));

    session.update(cx, |session, cx| session.toggle_command_palette(cx));
    cx.run_until_parked();
    assert!(!is_armed(cx));
    session.update(cx, |session, cx| session.toggle_command_palette(cx));
    cx.run_until_parked();
    assert!(!is_armed(cx), "it stays disarmed after the layer closes");

    arm(cx);
    session.update(cx, |session, cx| session.close_command_center(cx));
    cx.run_until_parked();
    assert!(!is_armed(cx));
}

#[gpui::test]
fn the_highlight_follows_its_row_and_ends_with_it(cx: &mut TestAppContext) {
    let (_session, ui) = open(cx);
    ui.update(cx, |ui, cx| {
        ui.set_drawn(drawn(&[thread("a"), device(1)]), &[folded(&[1])]);
        ui.step(1, cx);
        ui.step(1, cx);
        assert_eq!(ui.highlight, Some(device(1)));

        // A newer event folds into the row.
        ui.set_drawn(drawn(&[device(2), thread("a")]), &[folded(&[2, 1])]);
        assert_eq!(ui.highlight, Some(device(2)));

        ui.set_drawn(drawn(&[thread("a")]), &[]);
        assert_eq!(ui.highlight, None);
    });
}

#[gpui::test]
fn dismissing_an_event_moves_the_highlight_to_the_next_event(cx: &mut TestAppContext) {
    let (_session, ui) = open(cx);
    ui.update(cx, |ui, _| {
        ui.set_drawn(drawn(&[thread("a"), device(1), device(2)]), &[]);
        ui.highlight = Some(device(1));
        ui.step_off_event();
        assert_eq!(ui.highlight, Some(device(2)));
        ui.step_off_event();
        assert_eq!(ui.highlight, Some(device(1)));
        ui.set_drawn(drawn(&[thread("a"), device(1)]), &[folded(&[1])]);
        ui.step_off_event();
        assert_eq!(ui.highlight, None);
    });
}

#[gpui::test]
fn a_thread_that_changed_between_the_clicks_is_stopped_as_it_was_armed(cx: &mut TestAppContext) {
    let (session, ui) = open_threads(cx);
    let click = |cx: &mut TestAppContext| {
        ui.update(cx, |ui, cx| {
            ui.arming.press();
            let confirmed = ui.click_stop("a", cx);
            ui.arming.release();
            confirmed
        })
    };
    let armed = session.read_with(cx, |s, cx| {
        let now = cx.background_executor().now();
        StopTarget::arm("a", &s.snapshot, now).expect("it is loaded")
    });
    assert_eq!(click(cx), None, "the first click only arms");
    put_threads(&session, 9, cx);
    assert_eq!(click(cx), Some(armed));
    assert_eq!(click(cx), None, "one more click only arms");
}

#[gpui::test]
fn stop_of_a_thread_without_a_revision_says_why_and_does_not_arm(cx: &mut TestAppContext) {
    let (session, ui) = open_threads(cx);
    put_threads(&session, 0, cx);
    ui.update(cx, |ui, cx| {
        assert_eq!(ui.click_stop("a", cx), None);
        assert_eq!(ui.arming.shown(), None);
    });
    session.read_with(cx, |s, _| {
        assert!(s.toasts.iter().any(|t| t.title.contains("still loading")));
    });
}
