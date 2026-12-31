//! Toasts beside the open drawer, over it, and in the smallest window.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, MISSION_SEARCH, THREAD_MAP_VIEW};
use akort_gpui::session::{ToastKind, ToastUndoAction};
use akort_gpui::views::agent_chat::selectable_text::active_selection;
use gpui::{
    MouseButton, MouseExitEvent, Pixels, ScrollDelta, ScrollEvent, TestAppContext, point, px,
};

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

fn shown(app: &Center) -> Vec<u64> {
    app.read(|s| s.toasts.iter().map(|t| t.id).collect())
}

fn wait(app: &mut Center, seconds: u64) {
    app.vcx
        .executor()
        .advance_clock(Duration::from_secs(seconds));
    app.vcx.run_until_parked();
}

fn point_at(app: &mut Center, place: Point<Pixels>) {
    app.vcx
        .simulate_mouse_move(place, None, Modifiers::default());
    app.vcx.run_until_parked();
}

/// The toasts whose Dismiss button is at `place`, inside the stack.
fn dismissed_at(app: &mut Center, place: Point<Pixels>) -> Vec<u64> {
    assert!(app.bounds("toast-stack").contains(&place));
    let toasts = shown(app).into_iter();
    toasts
        .filter(|id| app.bounds(&format!("toast-dismiss-{id}")).contains(&place))
        .collect()
}

#[gpui::test]
fn the_button_under_the_pointer_stays_there_when_toasts_arrive(cx: &mut TestAppContext) {
    use ToastKind::{Error, Undo};
    // Fewer than fit, just as many, and more, each with the pointer on the oldest and the newest in view.
    for (count, at_end) in [(1, true), (2, false), (3, true), (4, false), (5, true)] {
        for arriving in [[Error].as_slice(), &[Undo], &[Error, Undo, Error]] {
            let mut app = open_smallest(cx);
            push(&mut app, Undo);
            for _ in 1..count {
                push(&mut app, Error);
            }
            let over = app.bounds("toast-stack").center();
            wheel(&mut app, over, if at_end { -500.0 } else { 0.0 });
            let mut in_view = shown(&app);
            in_view.retain(|id| is_in_view(&mut app, *id));
            let target = if at_end {
                in_view[0]
            } else {
                *in_view.last().unwrap()
            };
            let place = app.bounds(&format!("toast-dismiss-{target}")).center();
            point_at(&mut app, place);
            assert_eq!(dismissed_at(&mut app, place), [target]);

            let case = format!("{count} toasts, then {arriving:?}");
            let mut expected = shown(&app);
            for kind in arriving {
                expected.push(push(&mut app, *kind));
                assert_eq!(dismissed_at(&mut app, place), [target], "{case}");
            }
            assert_eq!(shown(&app), expected, "nothing is dropped: {case}");
            app.click_at(place);
            expected.retain(|id| *id != target);
            assert_eq!(shown(&app), expected, "only that one goes: {case}");
        }
    }
}

#[gpui::test]
fn a_new_undo_waits_for_the_pointer_to_leave_and_then_has_its_full_time(cx: &mut TestAppContext) {
    let (mut app, _) = open_scrolled(cx);
    let new = push(&mut app, ToastKind::Undo);
    assert!(
        !is_in_view(&mut app, new),
        "nothing moves under the pointer"
    );
    wait(&mut app, 60);
    assert_eq!(shown(&app).len(), 6);
    move_pointer_away(&mut app);
    assert!(is_in_view(&mut app, new));
    assert_eq!(shown(&app).len(), 5, "the surplus is gone");
    wait(&mut app, 4);
    assert!(shown(&app).contains(&new));
    wait(&mut app, 5);
    assert!(shown(&app).is_empty());
}

/// Between two cards that are in view.
fn gap(app: &mut Center) -> Point<Pixels> {
    let stack = app.bounds("toast-stack");
    let cards = shown(app).into_iter();
    let cards: Vec<_> = cards
        .map(|id| app.bounds(&format!("toast-card-{id}")))
        .collect();
    let mut below = cards.iter().map(|card| card.bottom() + px(4.0));
    let y = below.find(|y| {
        let is_free = !cards.iter().any(|c| c.top() <= *y && *y <= c.bottom());
        is_free && *y > stack.top() + px(20.0) && *y < stack.bottom() - px(20.0)
    });
    point(stack.center().x, y.expect("a gap in view"))
}

#[gpui::test]
fn leaving_through_a_gap_shows_the_new_toast_too(cx: &mut TestAppContext) {
    let (mut app, _) = open_scrolled(cx);
    let gap = gap(&mut app);
    point_at(&mut app, gap);
    assert!(
        app.read(|s| s.toasts.iter().all(|t| !t.hovered)),
        "on no card"
    );
    let new = push(&mut app, ToastKind::Error);
    wait(&mut app, 60);
    assert_eq!(shown(&app).len(), 6, "a gap is part of the stack");
    assert!(!is_in_view(&mut app, new));
    move_pointer_away(&mut app);
    assert!(is_in_view(&mut app, new));
}

type Act = fn(&mut Center);

#[gpui::test]
fn toasts_under_a_resting_pointer_go_on_once_it_no_longer_counts(cx: &mut TestAppContext) {
    let ends: [(&str, Act); 3] = [
        ("a menu covers them", |app| {
            let agent = AGENT_CLIENT.to_owned();
            app.act(|s, cx| s.open_context_menu_in_window(agent, (10.0, 10.0), None, cx));
        }),
        ("the pointer leaves the window", |app| {
            app.vcx.simulate_event(MouseExitEvent::default());
            app.vcx.run_until_parked();
        }),
        ("the drawer closes and the pointer leaves", |app| {
            app.press("escape");
            assert!(!app.drawer_open() && !shown(app).is_empty());
            move_pointer_away(app);
        }),
    ];
    for (name, end) in ends {
        let (mut app, _) = open_scrolled(cx);
        wait(&mut app, 60);
        assert_eq!(shown(&app).len(), 5, "held before {name}");
        end(&mut app);
        wait(&mut app, 9);
        assert!(shown(&app).is_empty(), "{name}");
    }
}

#[gpui::test]
fn an_inactive_window_holds_no_toast(cx: &mut TestAppContext) {
    let (mut app, _) = open_scrolled(cx);
    assert!(app.read(DesktopSession::is_toast_stack_hovered));
    // Asked before the next frame, for which the test platform puts the pointer at the origin.
    let held = Rc::new(Cell::new(None));
    let seen = Rc::clone(&held);
    let session = app.session.clone();
    let _watch = app.vcx.update(|window, cx| {
        session.update(cx, |_, cx| {
            cx.observe_window_activation(window, move |s, _, _| {
                seen.set(Some(s.is_toast_stack_hovered()));
            })
        })
    });
    app.vcx.run_until_parked();
    held.set(None);
    app.vcx.deactivate_window();
    assert_eq!(held.get(), Some(false));
    wait(&mut app, 9);
    assert!(shown(&app).is_empty());
}

#[gpui::test]
fn a_pointer_that_leaves_the_window_changes_no_text_selection(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.act(|s, cx| assert!(s.open_agent_inline_by_id(AGENT_MAP_VIEW, cx)));
    app.wait(|s| {
        s.snapshot
            .transcript
            .threads()
            .any(|(id, _)| id == THREAD_MAP_VIEW)
    });
    push(&mut app, ToastKind::Error);
    let chat = app.bounds("agent-chat-transcript");
    let (left, none) = (MouseButton::Left, Modifiers::default());
    let selection = |app: &mut Center| app.vcx.update(|_, cx| active_selection(cx));
    let mut y = chat.top() + px(10.0);
    // Presses down the thread until one lands in a text.
    let start = loop {
        assert!(y < chat.bottom(), "a text in the thread");
        let place = point(chat.left() + px(60.0), y);
        app.vcx.simulate_mouse_down(place, left, none);
        if selection(&mut app).is_some_and(|s| s.dragging) {
            break place;
        }
        app.vcx.simulate_mouse_up(place, left, none);
        y += px(6.0);
    };
    let end = start + point(px(80.0), px(0.0));
    app.vcx.simulate_mouse_move(end, Some(left), none);
    let selected = selection(&mut app).expect("a selection");
    assert!(selected.dragging && selected.head_offset > selected.anchor_offset);

    app.vcx.simulate_event(MouseExitEvent::default());
    app.vcx.run_until_parked();
    assert_eq!(selection(&mut app), Some(selected));
}

#[gpui::test]
fn an_inactive_window_begins_no_hold_under_a_resting_pointer(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    app.vcx.deactivate_window();
    let toasts: Vec<u64> = (0..3).map(|_| push(&mut app, ToastKind::Error)).collect();
    let lowest = app.bounds(&format!("toast-card-{}", toasts[0])).center();
    point_at(&mut app, lowest);
    wait(&mut app, 3);
    push(&mut app, ToastKind::Error);
    wait(&mut app, 6);
    assert_eq!(shown(&app).len(), 1, "it slid under the pointer");
    wait(&mut app, 3);
    assert!(shown(&app).is_empty());
}

#[gpui::test]
fn after_a_key_press_a_flood_still_spares_the_toast_under_the_pointer(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    let oldest = push(&mut app, ToastKind::Error);
    let place = app.bounds(&format!("toast-dismiss-{oldest}")).center();
    point_at(&mut app, place);
    app.press("j");
    let newer: Vec<u64> = (0..25).map(|_| push(&mut app, ToastKind::Error)).collect();
    assert_eq!(shown(&app).len(), 20);
    assert!(!shown(&app).contains(&newer[0]), "another one was dropped");
    assert_eq!(dismissed_at(&mut app, place), [oldest]);
}

#[gpui::test]
fn after_the_last_toast_is_dismissed_by_hand_the_next_one_leaves(cx: &mut TestAppContext) {
    let mut app = open_smallest(cx);
    let only = push(&mut app, ToastKind::Error);
    app.hover(&format!("toast-dismiss-{only}"));
    app.click(&format!("toast-dismiss-{only}"));
    assert!(shown(&app).is_empty());
    move_pointer_away(&mut app);
    push(&mut app, ToastKind::Error);
    wait(&mut app, 9);
    assert!(shown(&app).is_empty());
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
