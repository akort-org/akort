//! What repaints header, chat, overlays and the open Command Center drawer, counted by `scale_counters`.

use std::sync::Arc;
use std::time::Duration;

use akort_client::ActivityFeed;
use gpui::{TestAppContext, px, size};

use crate::v1;
use crate::window_tests::scale::ScaleApp;
use akort_ui_kit::layout::compute_layout;
use akort_ui_kit::scale_counters::{REGIONS, Region};
use akort_ui_session::session::ToastUndoAction;
use akort_ui_session::test_support::scale::{
    Scale, coordinator_id, mission_id, put_row, row_id as transcript_row_id,
};

const HEADER: usize = Region::Header as usize;
const CHAT: usize = Region::Chat as usize;
const PANEL: usize = Region::Panel as usize;
const OVERLAYS: usize = Region::Overlays as usize;
const CENTER: usize = Region::Center as usize;

fn row_id(cursor: u64) -> String {
    format!("{cursor:020}-{cursor:032x}")
}

/// Every row is about a thread of its own, so none folds.
fn put_event(feed: &mut ActivityFeed, cursor: u64, kind: v1::ActivityKind) {
    let severity = match kind {
        v1::ActivityKind::AgentFailed => v1::ActivitySeverity::Error,
        _ => v1::ActivitySeverity::Success,
    };
    let at = chrono::DateTime::from_timestamp(1_778_544_000 + cursor as i64, 0);
    let row = v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: "activity".to_owned(),
            id: row_id(cursor),
            ..Default::default()
        }),
        kind: Some(kind as i32),
        severity: Some(severity as i32),
        occurred_at: Some(akort_proto::utc_to_timestamp(at.expect("a valid time"))),
        mission_id: Some(format!("journal-{cursor}")),
        count: 1,
        ..Default::default()
    };
    feed.rows.insert(row_id(cursor), row);
    feed.loads = feed.loads.max(1);
}

/// A settled active window over a chat, with the drawer open or closed.
fn open(drawer: bool, cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 20,
        agents: 10,
        threads: 4,
        projects: 3,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.vcx.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    app.publish(|next| {
        let feed = Arc::make_mut(&mut next.activity);
        put_event(feed, 1, v1::ActivityKind::ThreadFinished);
    });
    if drawer {
        app.act(|s, cx| s.toggle_command_center(cx));
        assert!(
            app.vcx
                .debug_bounds("cc-event-host-00000000000000000001-00000000000000000000000000000001")
                .is_some()
        );
    }
    settle(&mut app);
    app
}

/// Also runs what waits for the next frame, so that a late repaint is counted.
fn next_frames(app: &mut ScaleApp) {
    for _ in 0..3 {
        app.vcx.run_until_parked();
        app.vcx.update(|window, cx| window.simulate_next_frame(cx));
        app.vcx.run_until_parked();
    }
}

fn settle(app: &mut ScaleApp) {
    app.vcx.executor().advance_clock(Duration::from_millis(400));
    next_frames(app);
    app.take_counts();
}

fn renders(app: &mut ScaleApp) -> [usize; REGIONS] {
    next_frames(app);
    app.take_counts().renders
}

fn publish_event(app: &mut ScaleApp, cursor: u64, kind: v1::ActivityKind) {
    app.publish(|next| put_event(Arc::make_mut(&mut next.activity), cursor, kind));
}

fn shows(app: &mut ScaleApp, selector: String) -> bool {
    app.vcx
        .debug_bounds(Box::leak(selector.into_boxed_str()))
        .is_some()
}

fn stream_elsewhere(app: &mut ScaleApp) -> [usize; REGIONS] {
    for n in 0..100 {
        app.publish(|next| put_row(next, 1, 1_000 + n, format!("Message {n}")));
    }
    app.session.read_with(&app.vcx, |s, _| {
        let last = s.snapshot.transcript.get(&transcript_row_id(1, 1_099));
        assert!(last.is_some(), "the messages arrived");
    });
    renders(app)
}

fn push_undo(app: &mut ScaleApp) -> u64 {
    let mut toast = 0;
    app.act(|s, cx| {
        let mission_id = mission_id(1);
        let undo = ToastUndoAction::OpenThread { mission_id };
        toast = s.push_undo_toast("Thread archived", "Undo", undo, cx);
    });
    toast
}

fn show_dialog(app: &mut ScaleApp) {
    app.publish(|next| {
        let request = v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                kind: "requests".to_owned(),
                id: "modal".to_owned(),
                revision: 1,
                ..Default::default()
            }),
            source_id: coordinator_id(0),
            body: Some(v1::owner_request::Body::ActionPrompt(
                v1::ActionPromptBody {
                    title: "Sign in again".to_owned(),
                    surface: Some(v1::PromptSurface::Modal as i32),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        Arc::make_mut(&mut next.requests).insert("modal".to_owned(), request);
    });
    assert!(app.vcx.debug_bounds("action-prompt-modal").is_some());
    settle(app);
}

#[gpui::test]
fn messages_of_another_thread_repaint_neither_drawer_nor_overlays(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    let counts = stream_elsewhere(&mut app);
    assert_eq!((counts[CENTER], counts[OVERLAYS]), (0, 0), "{counts:?}");
}

#[gpui::test]
fn messages_of_another_thread_repaint_nothing_beside_an_undo_toast(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    let toast = push_undo(&mut app);
    let card = format!("toast-card-{toast}");
    settle(&mut app);
    for n in 0..100 {
        app.publish(|next| put_row(next, 1, 1_000 + n, format!("Message {n}")));
        assert!(shows(&mut app, card.clone()), "gone at message {n}");
    }
    let counts = renders(&mut app);
    assert_eq!((counts[CENTER], counts[OVERLAYS]), (0, 0), "{counts:?}");
    assert!(shows(&mut app, card.clone()));
    app.act(|s, cx| s.dismiss_toast(toast, cx));
    assert!(!shows(&mut app, card));
}

#[gpui::test]
fn messages_of_another_thread_repaint_nothing_under_a_dialog(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    show_dialog(&mut app);
    let counts = stream_elsewhere(&mut app);
    assert_eq!((counts[CENTER], counts[OVERLAYS]), (0, 0), "{counts:?}");
    assert!(shows(&mut app, "action-prompt-modal".to_owned()));
}

#[gpui::test]
fn the_open_chat_streams_under_a_dialog_without_repainting_the_drawer(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    show_dialog(&mut app);
    for n in 0..100 {
        app.publish(|next| put_row(next, 0, 19, format!("Streamed up to {n}")));
    }
    let counts = renders(&mut app);
    assert!(counts[CHAT] > 0, "the chat itself follows: {counts:?}");
    assert_eq!((counts[CENTER], counts[OVERLAYS]), (0, 0), "{counts:?}");
    assert!(shows(&mut app, "action-prompt-modal".to_owned()));
}

#[gpui::test]
fn one_tick_of_the_ages_draws_the_open_drawer_once_and_no_chat(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    // `settle` has used 400 ms of the first tick.
    app.vcx.executor().advance_clock(Duration::from_secs(29));
    assert_eq!(renders(&mut app), [0; REGIONS], "not yet");
    app.vcx.executor().advance_clock(Duration::from_secs(1));
    let counts = renders(&mut app);
    let drawn = (
        counts[CENTER],
        counts[CHAT],
        counts[OVERLAYS],
        counts[HEADER],
    );
    assert_eq!(drawn, (1, 0, 0, 0), "{counts:?}");
}

#[gpui::test]
fn a_toast_that_comes_and_goes_does_not_repaint_the_drawer(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    let toast = push_undo(&mut app);
    let card = format!("toast-card-{toast}");
    let shown = renders(&mut app);
    assert!(shows(&mut app, card.clone()) && shown[OVERLAYS] > 0);
    // It leaves by itself, as every Undo does after 5 s.
    app.vcx.executor().advance_clock(Duration::from_secs(6));
    let gone = renders(&mut app);
    assert!(!shows(&mut app, card) && gone[OVERLAYS] > 0);
    assert_eq!((shown[CENTER], gone[CENTER]), (0, 0));
}

#[gpui::test]
fn an_event_that_is_no_failure_repaints_header_and_drawer_at_most_once(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    publish_event(&mut app, 2, v1::ActivityKind::ThreadFinished);
    let counts = renders(&mut app);
    assert!(counts[HEADER] <= 1, "{counts:?}");
    assert_eq!((counts[CENTER], counts[CHAT]), (1, 0), "{counts:?}");
}

#[gpui::test]
fn a_visible_failure_repaints_header_and_drawer_at_most_twice(cx: &mut TestAppContext) {
    // Once for the new row, and once because its read mark lowers the count again.
    let mut app = open(true, cx);
    publish_event(&mut app, 2, v1::ActivityKind::AgentFailed);
    let counts = renders(&mut app);
    let is_read = app
        .session
        .read_with(&app.vcx, |s, _| s.center.marks.is_read(&row_id(2)));
    assert!(is_read, "it was on screen");
    assert!((1..=2).contains(&counts[HEADER]), "{counts:?}");
    assert!((1..=2).contains(&counts[CENTER]), "{counts:?}");
    assert_eq!(counts[CHAT], 0, "{counts:?}");
}

#[gpui::test]
fn no_event_repaints_a_chat_or_its_panel_while_the_drawer_is_closed(cx: &mut TestAppContext) {
    let mut app = open(false, cx);
    for (cursor, kind) in [
        (2, v1::ActivityKind::ThreadFinished),
        (3, v1::ActivityKind::AgentFailed),
    ] {
        publish_event(&mut app, cursor, kind);
        let counts = renders(&mut app);
        // Only a failure changes what the header shows.
        let is_failure = kind == v1::ActivityKind::AgentFailed;
        assert_eq!(counts[HEADER], usize::from(is_failure), "{counts:?}");
        let others = (counts[CENTER], counts[CHAT], counts[PANEL]);
        assert_eq!(others, (0, 0, 0), "{counts:?}");
    }
}

#[gpui::test]
fn the_open_drawer_follows_a_resize_and_comes_to_rest(cx: &mut TestAppContext) {
    let mut app = open(true, cx);
    for (width, height, drawer_w) in [
        (2560.0, 1440.0, 480.0),
        (900.0, 1200.0, 420.0),
        (480.0, 800.0, 420.0),
        (460.0, 800.0, 460.0),
        (1512.0, 960.0, 420.0),
    ] {
        app.vcx.simulate_resize(size(px(width), px(height)));
        let counts = renders(&mut app);
        let layout = compute_layout(width, height, false, false);
        let drawer = app.vcx.debug_bounds("cc-drawer").expect("the drawer");
        assert_eq!(drawer.right(), px(width));
        assert_eq!(drawer.size.width, px(drawer_w));
        assert_eq!(drawer.top(), px(layout.chrome.bottom()));
        assert_eq!(drawer.bottom(), px(layout.status.y));
        assert!((1..=2).contains(&counts[CENTER]), "{width}: {counts:?}");
        assert!(
            counts.iter().all(|count| *count <= 2),
            "{width}: {counts:?}"
        );
        assert!(
            counts[HEADER] >= 1 && counts[CHAT] >= 1,
            "{width}: {counts:?}"
        );
        // Whatever the resize still has under way would be drawn, and counted, in this second.
        app.vcx.executor().advance_clock(Duration::from_secs(1));
        assert_eq!(renders(&mut app), [0; REGIONS], "{width}: it is at rest");
    }
}
