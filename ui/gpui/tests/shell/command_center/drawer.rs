//! The drawer over a thread: what it shows, where it lies, and what closing it gives back.

use akort_client::shadow::atlas::MISSION_SEARCH;
use akort_gpui::session::Failure;
use gpui::{ScrollDelta, ScrollEvent, TestAppContext, point, px};

use super::*;

const DRAFT: &str = "Half a thought";

type Close = fn(&mut Center);

const CLOSINGS: [(&str, Close); 4] = [
    ("Escape", |app| app.press("escape")),
    ("the button", |app| app.click("cc-drawer-close")),
    ("a click outside", |app| {
        app.click_at(point(px(300.0), px(400.0)))
    }),
    ("the shortcut", |app| app.press("ctrl-shift-a")),
];

/// Opens the drawer over a draft, presses a control in it, and closes it in each way.
fn press_and_close(cx: &mut TestAppContext, press: fn(&mut Center)) {
    for (name, close) in CLOSINGS {
        let mut app = Center::open(cx);
        app.type_text(DRAFT);
        app.record([failure("Address import")]);
        app.open_drawer();
        let drawer = app.focused().expect("the drawer has the focus");
        press(&mut app);
        assert!(app.drawer_open(), "{name}");
        let holds = app
            .vcx
            .update(|window, cx| drawer.contains_focused(window, cx));
        assert!(holds, "the focus stays in the drawer before {name}");

        close(&mut app);
        assert!(!app.drawer_open(), "{name} closes it");
        assert!(app.composer_has_focus(), "{name} gives the focus back");
        app.type_text("!");
        assert_eq!(app.draft(), format!("{DRAFT}!"), "{name}");
    }
}

#[gpui::test]
fn typing_does_not_reach_the_composer_and_escape_gives_back_focus_and_draft(
    cx: &mut TestAppContext,
) {
    let mut app = Center::open(cx);
    app.type_text(DRAFT);
    app.open_drawer();
    assert!(!app.composer_has_focus());
    app.type_text("xyz");
    assert_eq!(app.draft(), DRAFT);
    app.press("escape");
    assert!(!app.drawer_open() && app.composer_has_focus());
    app.type_text("!");
    assert_eq!(app.draft(), format!("{DRAFT}!"));
}

#[gpui::test]
fn after_a_click_on_clear_every_way_to_close_returns_to_the_composer(cx: &mut TestAppContext) {
    press_and_close(cx, |app| {
        app.click("cc-recent-clear");
        assert!(!app.shows("cc-recent-clear"), "the click was handled");
    });
}

#[gpui::test]
fn after_a_click_on_a_rows_button_every_way_to_close_returns_to_the_composer(
    cx: &mut TestAppContext,
) {
    press_and_close(cx, |app| {
        let row = format!("cc-thread-{MISSION_SEARCH}");
        app.click_in_row(&row, &format!("{row}-pause"));
        app.wait(|s| {
            s.shadow
                .as_ref()
                .is_some_and(|s| s.dispatch_count("pause_tree") == 1)
        });
    });
}

#[gpui::test]
fn a_click_on_the_chat_closes_the_drawer_and_does_not_reach_the_chat(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    let card = ["agent-map-view", "agent-client", "agent-events"]
        .map(|agent| format!("spawn-card-{agent}"))
        .into_iter()
        .find(|card| app.shows(card))
        .expect("an agent's card in the chat");
    app.open_drawer();
    app.click(&card);
    assert!(!app.drawer_open());
    assert!(app.read(|s| s.inline_agent.is_none()), "only closed");
    app.click(&card);
    assert!(app.read(|s| s.inline_agent.is_some()), "the card works");
}

#[gpui::test]
fn a_busy_host_stays_within_the_limits_scrolls_and_fits_every_window(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    // As many as the host's journal and the log of this device can hold.
    let events = app.record((0..1_000).map(|n| failure(&format!("Failure {n}"))));
    app.act(|s, cx| {
        for n in 0..200 {
            s.report_failure(Failure::read(format!("Action {n}")), cx);
        }
    });
    app.edit(|snapshot| {
        let journal = snapshot.activity.clone();
        quiet(snapshot);
        snapshot.activity = journal;
        put_questions(snapshot, 40);
        put_running_threads(snapshot, 30);
    });
    let counts = app.read(|s| (s.snapshot.activity.rows.len(), s.center.log.len()));
    assert_eq!(counts, (1_000, 200));
    let logged = app.read(|s| s.center.log.iter().map(|e| e.id).collect::<Vec<_>>());
    let requests: Vec<_> = (0..40).map(|n| format!("cc-req-question-{n:02}")).collect();
    let threads: Vec<_> = (0..30)
        .map(|n| format!("cc-thread-running-{n:02}"))
        .collect();
    let events: Vec<_> = events
        .iter()
        .map(|id| format!("cc-event-host-{id}"))
        .chain(logged.iter().map(|id| format!("cc-event-device-{id}")))
        .collect();
    for (width, height) in [(1512.0, 960.0), (900.0, 1200.0), (480.0, 800.0)] {
        app.resize(width, height);
        app.open_drawer();
        let drawer = app.bounds("cc-drawer");
        assert_eq!(drawer.right(), px(width));
        assert!(drawer.left() >= px(0.0) && drawer.bottom() <= px(height));
        for (rows, limit) in [(&requests, 3), (&threads, 6), (&events, 20)] {
            let drawn: Vec<_> = rows.iter().filter(|row| app.shows(row)).cloned().collect();
            assert_eq!(drawn.len(), limit, "at {width}: {drawn:?}");
            for row in drawn {
                let row = app.bounds(&row);
                assert!(row.left() >= drawer.left() && row.right() <= drawer.right());
            }
        }
        assert!(app.shows("cc-more-needs") && app.shows("cc-more-ongoing"));

        let body = app.bounds("cc-drawer-body");
        assert!(app.bounds("cc-more-failures").top() > body.bottom());
        app.vcx.simulate_event(ScrollEvent {
            position: body.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-5_000.0))),
            ..Default::default()
        });
        app.vcx.run_until_parked();
        let last = app.bounds("cc-more-failures");
        assert!(last.top() >= body.top() && last.bottom() <= body.bottom());
        app.press("escape");
    }
}

#[gpui::test]
fn the_drawer_is_480_px_in_a_wide_window_and_fills_one_below_480(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.open_drawer();
    for (window, height, width) in [
        (1512.0, 960.0, 420.0),
        (2560.0, 1440.0, 480.0),
        (480.0, 800.0, 420.0),
        (479.0, 800.0, 479.0),
        (320.0, 640.0, 320.0),
    ] {
        app.resize(window, height);
        let drawer = app.bounds("cc-drawer");
        assert_eq!(drawer.size.width, px(width), "in a window of {window}");
        assert_eq!(drawer.right(), px(window));
        let (body, close) = (app.bounds("cc-drawer-body"), app.bounds("cc-drawer-close"));
        assert!(body.left() >= drawer.left() && body.right() <= drawer.right());
        assert!(close.right() <= drawer.right(), "at {window}: {close:?}");
    }
}

#[gpui::test]
fn all_quiet_shows_only_when_there_is_nothing_at_all(cx: &mut TestAppContext) {
    let mut app = Center::open_quiet(cx);
    app.open_drawer();
    let headers = ["cc-needs-header", "cc-ongoing-header", "cc-recent-header"];
    let body = app.bounds("cc-drawer-body");
    let empty = app.bounds("cc-empty-state");
    assert!(empty.left() >= body.left() && empty.right() <= body.right());
    assert!(!headers.iter().any(|header| app.shows(header)));

    app.edit(|snapshot| put_running_threads(snapshot, 1));
    assert!(!app.shows("cc-empty-state"));
    let shown = headers.map(|header| app.shows(header));
    assert_eq!(shown, [false, true, false], "empty sections are left out");
}

#[gpui::test]
fn of_four_prompts_only_the_one_the_drawer_does_not_list_keeps_a_banner(cx: &mut TestAppContext) {
    let mut app = Center::open_quiet(cx);
    let seed = |app: &mut Center, count: usize| {
        app.edit(|snapshot| {
            let requests = Arc::make_mut(&mut snapshot.requests);
            for n in 0..count {
                let id = format!("prompt-{n}");
                requests.insert(id.clone(), prompt(&id, v1::PromptSurface::Banner));
            }
        });
    };
    seed(&mut app, 3);
    assert!(app.shows("action-prompt-banner"), "over the thread");
    app.open_drawer();
    assert!(!app.shows("action-prompt-banner"), "all three are listed");

    seed(&mut app, 4);
    let listed = (0..4).filter(|n| app.shows(&format!("cc-req-prompt-{n}")));
    assert_eq!(listed.count(), 3);
    assert!(app.shows("action-prompt-banner"));
    let left = app.read(|s| s.shown_prompt_banner().and_then(|r| r.r#ref.clone()));
    let left = left.expect("the banner's request").id;
    assert!(!app.shows(&format!("cc-req-{left}")), "{left}");
}

#[gpui::test]
fn after_a_click_in_the_drawer_and_a_dialog_over_it_closing_returns_to_the_composer(
    cx: &mut TestAppContext,
) {
    let mut app = Center::open(cx);
    app.type_text(DRAFT);
    app.record([failure("Address import")]);
    app.open_drawer();
    let drawer = app.focused();
    app.click("cc-recent-clear");
    app.seed_prompt("dialog", v1::PromptSurface::Modal);
    assert!(app.shows("action-prompt-modal"));
    assert_ne!(app.focused(), drawer, "the dialog has the focus");
    app.press("escape");
    assert!(!app.shows("action-prompt-modal") && app.drawer_open());
    assert_eq!(app.focused(), drawer);
    app.press("escape");
    assert!(!app.drawer_open() && app.composer_has_focus());
    app.type_text("!");
    assert_eq!(app.draft(), format!("{DRAFT}!"));
}
