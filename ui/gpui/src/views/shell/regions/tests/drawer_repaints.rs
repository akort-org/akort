//! What a journal event repaints while the drawer is open, and which rows count as seen.

use gpui::{Modifiers, TestAppContext, size};

use super::*;
use akort_client::ActivityFeed;
use akort_ui_kit::scale_counters::Region;
use akort_ui_session::test_support::scale::mission_id;

const HEADER: usize = Region::Header as usize;
const CHAT: usize = Region::Chat as usize;
const CENTER: usize = Region::Center as usize;

pub(super) fn row_id(cursor: u64) -> String {
    format!("{cursor:020}-{cursor:032x}")
}

/// Each row is about a thread of its own, so none folds into another.
pub(super) fn put_event(feed: &mut ActivityFeed, cursor: u64, kind: v1::ActivityKind) {
    let is_failure = kind == v1::ActivityKind::AgentFailed;
    let severity = if is_failure {
        v1::ActivitySeverity::Error
    } else {
        v1::ActivitySeverity::Info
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

/// The drawer over a chat, in an active window without motion.
fn open_drawer(cx: &mut TestAppContext) -> ScaleApp {
    let mut app = open(cx);
    app.vcx.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        put_event(feed, 1, v1::ActivityKind::ThreadFinished);
    });
    app.act(|s, cx| s.toggle_command_center(cx));
    assert!(app.vcx.debug_bounds("cc-drawer").is_some());
    app.take_counts();
    app
}

fn unread(app: &ScaleApp, cursors: std::ops::Range<u64>) -> Vec<u64> {
    app.session.read_with(&app.vcx, |s, _| {
        let is_unread = |cursor: &u64| !s.center.marks.is_read(&row_id(*cursor));
        cursors.filter(is_unread).collect()
    })
}

#[gpui::test]
fn an_event_without_a_failure_repaints_the_drawer_once_and_no_chat(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        put_event(feed, 2, v1::ActivityKind::ThreadFinished);
    });
    let renders = app.take_counts().renders;
    assert!(renders[HEADER] <= 1, "{renders:?}");
    assert_eq!((renders[CENTER], renders[CHAT]), (1, 0));
}

#[gpui::test]
fn a_failure_on_screen_repaints_header_and_drawer_twice_and_no_chat(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        put_event(feed, 2, v1::ActivityKind::AgentFailed);
    });
    let renders = app.take_counts().renders;
    assert!(unread(&app, 2..3).is_empty(), "it was seen");
    assert_eq!((renders[HEADER], renders[CENTER]), (2, 2));
    assert_eq!(renders[CHAT], 0);
    assert_fresh(&mut app, "a failure was read");
}

#[gpui::test]
fn dismissing_an_event_repaints_no_chat(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    app.act(|s, cx| {
        let key = akort_ui_session::command_center::EventKey::Host(row_id(1));
        s.dismiss_event(&[key], cx);
    });
    let renders = app.take_counts().renders;
    assert_eq!((renders[CENTER], renders[CHAT]), (1, 0));
}

#[gpui::test]
fn rows_under_a_toast_stay_unread_until_it_leaves(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    app.act(|s, cx| s.close_command_center(cx));
    app.vcx.simulate_resize(size(px(400.0), px(600.0)));
    app.act(|s, cx| s.push_error_toast("Something failed", None, cx));
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        for cursor in 10..30 {
            put_event(feed, cursor, v1::ActivityKind::AgentFailed);
        }
    });
    app.act(|s, cx| s.toggle_command_center(cx));
    let covered = unread(&app, 10..30);
    app.act(|s, cx| {
        let toasts: Vec<u64> = s.toasts.iter().map(|toast| toast.id).collect();
        for toast in toasts {
            s.dismiss_toast(toast, cx);
        }
    });
    let unseen = unread(&app, 10..30);
    assert!(unseen.len() < covered.len(), "{covered:?} then {unseen:?}");
    assert!(!covered.contains(&29), "the newest was in the open");
    assert_eq!(
        covered[..unseen.len()],
        unseen,
        "only later rows were hidden"
    );
}

#[gpui::test]
fn a_press_beside_an_armed_stop_takes_it_back(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    // Its row must be drawn, because Stop is disarmed when the row leaves.
    app.publish(|snapshot| {
        let missions = Arc::make_mut(&mut snapshot.missions);
        let mission = missions.get_mut(&mission_id(0)).expect("the thread");
        mission.counts = Some(v1::AgentCounts {
            running: 1,
            ..Default::default()
        });
    });
    let ui = app
        .root
        .read_with(&app.vcx, |root, _| root.center_ui.clone());
    ui.update(&mut app.vcx, |ui, cx| {
        ui.click_stop(&mission_id(0), cx);
    });
    app.vcx.run_until_parked();
    let is_armed = |app: &ScaleApp| ui.read_with(&app.vcx, |ui, _| ui.arming.shown().is_some());
    assert!(is_armed(&app));
    let title = app.vcx.debug_bounds("cc-drawer").expect("the drawer");
    let place = title.origin + gpui::point(px(40.0), px(20.0));
    app.vcx.simulate_click(place, Modifiers::default());
    app.vcx.run_until_parked();
    assert!(!is_armed(&app));
}
