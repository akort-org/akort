//! A key answers only a request that is on screen as it was last drawn.

use gpui::TestAppContext;

use super::inbox_reveal::{ONE, chosen, is_answering, open_with, press, question};
use super::*;

/// Enough requests to push another one out of any window, all of them listed before it.
fn put_blocking(snapshot: &mut StoreSnapshot, thread: Option<usize>) {
    let requests = Arc::make_mut(&mut snapshot.requests);
    for n in 0..20 {
        let id = format!("blocking-{n:02}");
        let mut request = question(&id, thread);
        request.blocking = true;
        requests.insert(id, request);
    }
}

/// The inbox of a thread, or of the page, with `ONE` chosen and on screen.
fn open_inbox(on_page: bool, cx: &mut TestAppContext) -> (ScaleApp, Option<usize>) {
    let thread = (!on_page).then_some(0);
    let mut app = open_with(vec![question(ONE, thread)], cx);
    app.act(|s, cx| s.open_request(ONE, cx));
    assert_eq!(chosen(&mut app).as_deref(), Some(ONE));
    (app, thread)
}

fn is_in_sight(app: &mut ScaleApp) -> bool {
    let card = app.vcx.debug_bounds("inbox-card-one").expect("it is drawn");
    let viewport = app.vcx.update(|window, _| window.viewport_size());
    card.center().y > px(0.0) && card.center().y < viewport.height
}

fn check_pushed_away(on_page: bool, cx: &mut TestAppContext) {
    let (mut app, thread) = open_inbox(on_page, cx);
    press(&mut app, "ctrl-shift-.");
    app.publish(|snapshot| put_blocking(snapshot, thread));
    press(&mut app, "escape");
    assert!(!is_in_sight(&mut app));

    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app, ONE), "nobody can see it");
    assert!(is_in_sight(&mut app), "the first press brings it into view");
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

#[gpui::test]
fn a_card_pushed_away_under_the_pause_menu_is_shown_first_in_the_tab(cx: &mut TestAppContext) {
    check_pushed_away(false, cx);
}

#[gpui::test]
fn a_card_pushed_away_under_the_pause_menu_is_shown_first_on_the_page(cx: &mut TestAppContext) {
    check_pushed_away(true, cx);
}

fn check_still_in_sight(on_page: bool, cx: &mut TestAppContext) {
    let (mut app, thread) = open_inbox(on_page, cx);
    press(&mut app, "ctrl-shift-.");
    app.publish(|snapshot| {
        let requests = Arc::make_mut(&mut snapshot.requests);
        requests.insert("two".to_owned(), question("two", thread));
    });
    press(&mut app, "escape");
    assert!(is_in_sight(&mut app));
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE), "one press is enough");
}

#[gpui::test]
fn a_card_still_in_sight_after_the_pause_menu_takes_one_press_in_the_tab(cx: &mut TestAppContext) {
    check_still_in_sight(false, cx);
}

#[gpui::test]
fn a_card_still_in_sight_after_the_pause_menu_takes_one_press_on_the_page(cx: &mut TestAppContext) {
    check_still_in_sight(true, cx);
}

#[gpui::test]
fn a_new_order_that_pushes_the_card_away_asks_for_a_second_press(cx: &mut TestAppContext) {
    let (mut app, thread) = open_inbox(false, cx);
    app.publish(|snapshot| put_blocking(snapshot, thread));
    assert!(!is_in_sight(&mut app));
    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app, ONE));
    assert!(is_in_sight(&mut app));
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

fn change_question(app: &mut ScaleApp, thread: Option<usize>) {
    app.publish(|snapshot| {
        let mut changed = question(ONE, thread);
        changed.r#ref.as_mut().expect("a ref").revision = 2;
        Arc::make_mut(&mut snapshot.requests).insert(ONE.to_owned(), changed);
    });
}

fn check_changed_question(under_menu: bool, on_page: bool, cx: &mut TestAppContext) {
    let (mut app, thread) = open_inbox(on_page, cx);
    if under_menu {
        press(&mut app, "ctrl-shift-.");
    }
    change_question(&mut app, thread);
    if under_menu {
        press(&mut app, "escape");
    }
    assert!(is_in_sight(&mut app));
    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app, ONE), "another question was chosen");
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

#[gpui::test]
fn a_question_that_changed_must_be_chosen_again_in_the_tab(cx: &mut TestAppContext) {
    check_changed_question(false, false, cx);
}

#[gpui::test]
fn a_question_that_changed_must_be_chosen_again_on_the_page(cx: &mut TestAppContext) {
    check_changed_question(false, true, cx);
}

#[gpui::test]
fn a_question_that_changed_under_the_pause_menu_must_be_chosen_again(cx: &mut TestAppContext) {
    check_changed_question(true, false, cx);
}
