//! A stop carries the revision its owner saw at the first click, from every place that offers it.

mod host;

use akort_client::shadow::atlas::{AGENT_CLIENT, AGENT_MAP_VIEW, MISSION_LIVE, MISSION_SEARCH};
use akort_gpui::session::{CommandCenterView, ManagementView, STOP_WAITS};
use akort_ui_session::command_center::Action;
use gpui::TestAppContext;

use super::*;
use host::{Sent, Stops, note_stops};

const MENU: &str = "thread-menu";
const CONFIRM: &str = "menu-stop-all-confirm";
const LOADING: &str = "This thread is still loading. Try again in a moment.";

/// One place that offers Stop: how to get there, its first click and its second.
struct Way {
    name: &'static str,
    open: fn(&mut Center),
    first: fn(&mut Center),
    second: fn(&mut Center),
}

const WAYS: [Way; 4] = [
    Way {
        name: "drawer",
        open: |app| app.open_drawer(),
        first: |app| click_row(app, MISSION_LIVE),
        second: |app| click_row(app, MISSION_LIVE),
    },
    Way {
        name: "Home",
        open: |app| app.act(|s, cx| s.open_command_center(CommandCenterView::Ongoing, cx)),
        first: |app| click_row(app, MISSION_LIVE),
        second: |app| click_row(app, MISSION_LIVE),
    },
    Way {
        name: "thread menu",
        open: |app| app.click("pause-tree-chevron"),
        first: |app| app.click("menu-stop-all"),
        second: |app| app.click(CONFIRM),
    },
    Way {
        name: "shortcut",
        open: |_| {},
        first: |app| app.press("ctrl-shift-."),
        second: |app| app.click(CONFIRM),
    },
];

fn click_row(app: &mut Center, thread: &str) {
    let row = format!("cc-thread-{thread}");
    app.click_in_row(&row, &format!("{row}-stop"));
}

/// Shows two running threads and nothing else, both at `revision`.
fn show(app: &mut Center, revision: Option<u64>) {
    app.edit(|snapshot| {
        quiet(snapshot);
        let missions = Arc::make_mut(&mut snapshot.missions);
        for id in [MISSION_LIVE, MISSION_SEARCH] {
            let mission = missions.get_mut(id).expect("the thread");
            mission.pause_phase = Some(v1::PausePhase::Live as i32);
            mission.counts = Some(v1::AgentCounts {
                running: 2,
                ..Default::default()
            });
            mission.r#ref = revision.map(|revision| v1::Ref {
                kind: "mission".to_owned(),
                id: id.to_owned(),
                revision,
                ..Default::default()
            });
        }
    });
}

fn open(revision: Option<u64>, cx: &mut TestAppContext) -> (Center, Arc<Stops>) {
    let mut app = Center::open(cx);
    let stops = app.session.update(&mut app.vcx, |s, _| note_stops(s));
    app.vcx.run_until_parked();
    show(&mut app, revision);
    (app, stops)
}

/// Every stop the host has got once all sent work is done.
fn sent(app: &mut Center, stops: &Stops) -> Vec<Sent> {
    let rt = app.read(|s| s.rt.clone());
    for _ in 0..32 {
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        app.vcx.run_until_parked();
    }
    stops.sent()
}

fn stop_all(thread: &str, revision: u64) -> Sent {
    ("stop_all", thread.to_owned(), revision)
}

fn has_toast(app: &Center, title: &str) -> bool {
    app.read(|s| s.toasts.iter().any(|toast| toast.title.as_ref() == title))
}

#[gpui::test]
fn the_request_carries_the_revision_of_the_first_click(cx: &mut TestAppContext) {
    for way in WAYS {
        let (mut app, stops) = open(Some(7), cx);
        (way.open)(&mut app);
        (way.first)(&mut app);
        show(&mut app, Some(9));
        (way.second)(&mut app);
        let expected = [stop_all(MISSION_LIVE, 7)];
        assert_eq!(sent(&mut app, &stops), expected, "{}", way.name);
    }
}

#[gpui::test]
fn without_a_revision_nothing_arms_and_a_message_shows(cx: &mut TestAppContext) {
    for way in WAYS {
        for unknown in [None, Some(0)] {
            let (mut app, stops) = open(unknown, cx);
            (way.open)(&mut app);
            for _ in 0..2 {
                (way.first)(&mut app);
                assert!(has_toast(&app, LOADING), "{} {unknown:?}", way.name);
                assert!(!app.shows(CONFIRM), "{} {unknown:?}", way.name);
            }
            let sent = sent(&mut app, &stops);
            assert!(sent.is_empty(), "{} {unknown:?}: {sent:?}", way.name);
        }
    }
}

#[gpui::test]
fn one_click_stops_without_a_revision_are_refused_too(cx: &mut TestAppContext) {
    for subtree in [false, true] {
        let (mut app, stops) = open(None, cx);
        app.act(|s, cx| {
            let target = s.resolve_agent_target(AGENT_CLIENT).expect("the agent");
            s.stop_thread(&target, subtree, cx);
        });
        assert!(has_toast(&app, LOADING));
        assert!(sent(&mut app, &stops).is_empty());
    }
}

#[gpui::test]
fn a_stop_that_nobody_confirmed_sends_nothing_and_says_so(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    app.act(|s, cx| s.run_action(Action::Stop(MISSION_LIVE.to_owned()), cx));
    let shown = app.read(|s| s.last_error.clone());
    assert!(shown.is_some_and(|text| text.starts_with("Nothing was stopped")));
    assert!(sent(&mut app, &stops).is_empty());
}

#[gpui::test]
fn agents_that_finish_or_start_leave_stop_armed_and_time_takes_it_back(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    app.press("ctrl-shift-.");
    for (running, done, revision) in [(1, 1, 8), (3, 1, 9)] {
        app.edit(|snapshot| {
            let missions = Arc::make_mut(&mut snapshot.missions);
            let mission = missions.get_mut(MISSION_LIVE).expect("the thread");
            mission.counts = Some(v1::AgentCounts {
                running,
                done,
                ..Default::default()
            });
            mission.r#ref.as_mut().expect("a ref").revision = revision;
        });
        assert!(app.shows(CONFIRM), "revision {revision}");
    }
    app.vcx.executor().advance_clock(STOP_WAITS);
    app.vcx.run_until_parked();
    assert!(app.shows(MENU) && !app.shows(CONFIRM));
    assert!(sent(&mut app, &stops).is_empty());
}

#[gpui::test]
fn a_click_on_another_thread_takes_the_first_one_back(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    app.open_drawer();
    click_row(&mut app, MISSION_LIVE);
    click_row(&mut app, MISSION_SEARCH);
    click_row(&mut app, MISSION_SEARCH);
    assert_eq!(sent(&mut app, &stops), [stop_all(MISSION_SEARCH, 7)]);
}

#[gpui::test]
fn newer_work_asks_again_with_the_revision_of_the_host(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    stops.refuse_with(Some(9));
    app.press("ctrl-shift-.");
    app.click(CONFIRM);
    let first = stop_all(MISSION_LIVE, 7);
    assert_eq!(
        sent(&mut app, &stops),
        std::slice::from_ref(&first),
        "no retry"
    );
    let (toast, detail) = app.read(|s| {
        let toast = s.toasts.last().expect("the question");
        assert_eq!(toast.title.as_ref(), "You started more work here.");
        (toast.id, toast.detail.clone().expect("which thread"))
    });
    assert!(detail.starts_with("Stop that too?"), "{detail}");

    stops.refuse_with(None);
    app.click(&format!("toast-action-{toast}"));
    let second = stop_all(MISSION_LIVE, 9);
    assert_eq!(sent(&mut app, &stops), [first, second]);
}

#[gpui::test]
fn one_click_stops_carry_the_revision_on_screen(cx: &mut TestAppContext) {
    for (subtree, method) in [(false, "stop_agent"), (true, "stop_subtree")] {
        let (mut app, stops) = open(Some(7), cx);
        stops.refuse_with(Some(9));
        app.act(|s, cx| {
            let target = s.resolve_agent_target(AGENT_MAP_VIEW).expect("the agent");
            s.stop_thread(&target, subtree, cx);
        });
        let expected = [(method, AGENT_MAP_VIEW.to_owned(), 7)];
        assert_eq!(sent(&mut app, &stops), expected, "sent once");
        let shown = app.read(|s| s.last_error.clone()).unwrap_or_default();
        assert!(shown.starts_with("You started more work here"), "{shown}");
    }
}

#[gpui::test]
fn another_thread_closes_the_menu_and_stops_nothing(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    app.press("ctrl-shift-.");
    assert!(app.shows(CONFIRM));
    app.act(|s, cx| s.select_mission(MISSION_SEARCH.to_owned(), cx));
    assert!(!app.shows(MENU));
    app.click("pause-tree-chevron");
    assert!(app.shows(MENU) && !app.shows(CONFIRM), "it is disarmed");
    assert!(sent(&mut app, &stops).is_empty());
}

#[gpui::test]
fn the_shortcut_does_nothing_unless_the_thread_is_in_sight(cx: &mut TestAppContext) {
    let (mut app, stops) = open(Some(7), cx);
    app.act(|s, cx| s.open_management(Some(ManagementView::Home), cx));
    app.press("ctrl-shift-.");
    assert!(!app.shows(MENU), "on Home");
    app.act(|s, cx| s.open_management(None, cx));
    app.open_drawer();
    app.press("ctrl-shift-.");
    assert!(!app.shows(MENU), "under the drawer");
    app.press("escape");
    app.press("ctrl-shift-.");
    assert!(app.shows(CONFIRM));
    assert!(sent(&mut app, &stops).is_empty());
}
