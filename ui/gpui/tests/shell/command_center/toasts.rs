//! Toasts beside the open drawer, over it, and in the smallest window.

use akort_client::shadow::atlas::MISSION_SEARCH;
use akort_gpui::session::{ToastKind, ToastUndoAction};
use gpui::{Pixels, ScrollDelta, ScrollEvent, TestAppContext, point, px};

use super::*;

fn push(app: &mut Center, kind: ToastKind) -> u64 {
    push_with(app, kind, "A toast", None)
}

fn push_with(app: &mut Center, kind: ToastKind, title: &str, detail: Option<&str>) -> u64 {
    let (title, detail) = (title.to_owned(), detail.map(|d| d.to_owned().into()));
    let undo = (kind == ToastKind::Undo).then(|| ToastUndoAction::OpenThread {
        mission_id: MISSION_SEARCH.to_owned(),
    });
    app.act(|s, cx| {
        s.push_toast_for_test(kind, title, detail, None, undo, cx);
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

/// The smallest window, where the drawer fills it and few toasts fit.
fn open_smallest(cx: &mut TestAppContext) -> Center {
    let mut app = Center::open(cx);
    app.resize(320.0, 320.0);
    app.open_drawer();
    app
}

fn wheel(app: &mut Center, position: Point<Pixels>, by: f32) {
    app.vcx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
}

fn top(app: &mut Center, toast: u64) -> Pixels {
    app.bounds(&format!("toast-card-{toast}")).top()
}

/// Whether the whole card lies inside the stack.
fn is_in_view(app: &mut Center, toast: u64) -> bool {
    let (card, stack) = (
        app.bounds(&format!("toast-card-{toast}")),
        app.bounds("toast-stack"),
    );
    card.top() >= stack.top() && card.bottom() <= stack.bottom()
}

fn run_undo(app: &mut Center, toast: u64) {
    let is_open = |app: &Center| app.read(|s| s.active_mission_id == MISSION_SEARCH);
    assert!(!is_open(app));
    app.click(&format!("toast-action-{toast}"));
    assert!(is_open(app), "it ran");
}

#[gpui::test]
fn at_320_px_an_older_undo_stays_reachable_under_newer_toasts(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    let undo = push(&mut app, ToastKind::Undo);
    let errors: Vec<u64> = (0..4).map(|_| push(&mut app, ToastKind::Error)).collect();
    let hidden = errors.iter().filter(|id| !is_in_view(&mut app, **id));
    assert!(hidden.count() > 0, "not all fit");
    assert!(is_in_view(&mut app, undo));
    run_undo(&mut app, undo);
}

#[gpui::test]
fn at_320_px_even_the_oldest_of_five_undos_can_be_scrolled_to(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    let undos: Vec<u64> = (0..5).map(|_| push(&mut app, ToastKind::Undo)).collect();
    let before = top(&mut app, undos[0]);
    assert!(!is_in_view(&mut app, undos[0]), "clipped at first");
    let over = app.bounds(&format!("toast-card-{}", undos[4])).center();
    wheel(&mut app, over, -500.0);
    assert!(top(&mut app, undos[0]) < before, "it moved up");
    assert!(is_in_view(&mut app, undos[0]));
    run_undo(&mut app, undos[0]);
}

#[gpui::test]
fn at_320_px_long_texts_leave_undo_reachable(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    let (title, detail) = ("A very long title ".repeat(12), "Many details ".repeat(40));
    let undo = push_with(&mut app, ToastKind::Undo, &title, Some(&detail));
    for _ in 0..4 {
        push_with(&mut app, ToastKind::Error, &title, Some(&detail));
    }
    let (card, button) = (
        app.bounds(&format!("toast-card-{undo}")),
        app.bounds(&format!("toast-action-{undo}")),
    );
    assert!(card.left() >= px(0.0) && card.right() <= px(320.0));
    assert!(button.left() >= card.left() && button.right() <= card.right());
    assert!(is_in_view(&mut app, undo));
    run_undo(&mut app, undo);
}

/// Five toasts scrolled to their end, with the pointer on them.
fn open_scrolled(cx: &mut TestAppContext) -> (Center, u64) {
    let mut app = open_smallest(cx);
    let toasts: Vec<u64> = (0..5).map(|_| push(&mut app, ToastKind::Error)).collect();
    let over = app.bounds("toast-stack").center();
    wheel(&mut app, over, -500.0);
    assert!(!is_in_view(&mut app, toasts[4]), "the newest is above");
    (app, toasts[4])
}

fn move_pointer_away(app: &mut Center) {
    app.vcx
        .simulate_mouse_move(point(px(2.0), px(100.0)), None, Modifiers::default());
    app.vcx.run_until_parked();
}

#[gpui::test]
fn a_new_toast_scrolls_into_view(cx: &mut TestAppContext) {
    let (mut app, _) = open_scrolled(cx);
    move_pointer_away(&mut app);
    let new = push(&mut app, ToastKind::Info);
    assert!(is_in_view(&mut app, new));
}

#[gpui::test]
fn a_new_toast_waits_until_the_pointer_leaves_the_stack(cx: &mut TestAppContext) {
    let (mut app, _) = open_scrolled(cx);
    let new = push(&mut app, ToastKind::Error);
    assert!(
        !is_in_view(&mut app, new),
        "nothing moves under the pointer"
    );
    move_pointer_away(&mut app);
    assert!(is_in_view(&mut app, new));
}

#[gpui::test]
fn a_scroll_by_hand_stays_until_another_toast_arrives(cx: &mut TestAppContext) {
    let (mut app, newest) = open_scrolled(cx);
    move_pointer_away(&mut app);
    app.act(|_, cx| cx.notify());
    assert!(!is_in_view(&mut app, newest));
}

/// The top of the drawer's first row after a wheel event at `position`, and before it.
fn drawer_moves(app: &mut Center, position: Point<Pixels>) -> bool {
    let before = app.bounds("cc-needs-header").top();
    wheel(app, position, -40.0);
    app.bounds("cc-needs-header").top() != before
}

#[gpui::test]
fn over_the_drawer_the_stack_takes_the_wheel(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.edit(|snapshot| {
        put_questions(snapshot, 3);
        put_running_threads(snapshot, 30);
    });
    app.resize(480.0, 800.0);
    app.open_drawer();
    let toast = push(&mut app, ToastKind::Error);
    let place = app.bounds(&format!("toast-card-{toast}")).center();
    assert!(!drawer_moves(&mut app, place));
    app.act(|s, cx| s.dismiss_toast(toast, cx));
    assert!(
        drawer_moves(&mut app, place),
        "without the toast it scrolls"
    );
}

#[gpui::test]
fn a_toast_beside_the_drawer_keeps_the_wheel_from_the_page_behind_it(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.resize(1200.0, 500.0);
    app.act(|s, cx| s.open_home(cx));
    let toast = push(&mut app, ToastKind::Error);
    let place = app.bounds(&format!("toast-card-{toast}")).center();
    let start = app.bounds("home-composer-field").top();
    wheel(&mut app, place, -60.0);
    assert_eq!(app.bounds("home-composer-field").top(), start);
    app.act(|s, cx| s.dismiss_toast(toast, cx));
    wheel(&mut app, place, -60.0);
    assert!(
        app.bounds("home-composer-field").top() < start,
        "without it"
    );
}
