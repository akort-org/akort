//! Toasts beside the open drawer, over it, and in the smallest window.

use akort_client::shadow::atlas::MISSION_SEARCH;
use akort_gpui::session::{ToastKind, ToastUndoAction};
use gpui::{ScrollDelta, ScrollEvent, TestAppContext, point, px};

use super::*;

fn push(app: &mut Center, kind: ToastKind) -> u64 {
    let undo = (kind == ToastKind::Undo).then(|| ToastUndoAction::OpenThread {
        mission_id: MISSION_SEARCH.to_owned(),
    });
    app.act(|s, cx| {
        s.push_toast(kind, "A toast", None, None, undo, None, cx);
    });
    app.read(|s| s.toasts.last().expect("the toast").id)
}

#[gpui::test]
fn a_toast_stands_left_of_the_drawer(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    let toast = push(&mut app, ToastKind::Info);
    let card = format!("toast-card-{toast}");
    let alone = app.bounds(&card);
    app.open_drawer();
    let (moved, drawer) = (app.bounds(&card), app.bounds("cc-drawer"));
    assert!(
        alone.right() > drawer.left(),
        "without the drawer it is there"
    );
    assert!(moved.right() < drawer.left());
}

#[gpui::test]
fn a_toast_over_a_narrow_drawer_takes_its_own_clicks(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.edit(|snapshot| {
        put_questions(snapshot, 3);
        put_running_threads(snapshot, 30);
    });
    app.resize(480.0, 800.0);
    app.open_drawer();
    let toast = push(&mut app, ToastKind::Info);
    let place = app.bounds(&format!("toast-dismiss-{toast}")).center();
    let threads = app.read(|s| s.snapshot.missions.keys().cloned().collect::<Vec<_>>());
    let is_under = |id: &String| {
        let row = app.vcx.debug_bounds(leak(format!("cc-thread-{id}")));
        row.is_some_and(|row| row.contains(&place))
    };
    assert!(threads.iter().any(is_under), "a row lies under the button");
    let (card, drawer) = (
        app.bounds(&format!("toast-card-{toast}")),
        app.bounds("cc-drawer"),
    );
    assert!(card.intersects(&drawer) && card.left() >= px(0.0));
    assert!(
        card.top() >= app.bounds("cc-drawer-body").top(),
        "the title bar stays free"
    );
    app.click(&format!("toast-dismiss-{toast}"));
    assert!(app.read(|s| s.toasts.is_empty()));
    assert!(app.drawer_open(), "the row under it opened no thread");
}

#[gpui::test]
fn at_320_px_an_older_undo_stays_reachable_under_newer_toasts(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(320.0, 320.0);
    app.open_drawer();
    let undo = push(&mut app, ToastKind::Undo);
    for _ in 0..4 {
        push(&mut app, ToastKind::Error);
    }
    app.click(&format!("toast-action-{undo}"));
    assert!(
        app.read(|s| s.active_mission_id == MISSION_SEARCH),
        "it ran"
    );
}

#[gpui::test]
fn at_320_px_even_the_oldest_of_five_undos_can_be_scrolled_to(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(320.0, 320.0);
    app.open_drawer();
    let undos: Vec<u64> = (0..5).map(|_| push(&mut app, ToastKind::Undo)).collect();
    let newest = app.bounds(&format!("toast-card-{}", undos[4]));
    app.vcx.simulate_event(ScrollEvent {
        position: newest.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-500.0))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
    app.click(&format!("toast-action-{}", undos[0]));
    assert!(
        app.read(|s| s.active_mission_id == MISSION_SEARCH),
        "it ran"
    );
}
