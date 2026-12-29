//! Jumps to a quoted message that is not loaded.

use crate::paged_client;
use crate::paged_client::{Page, message_id};
use crate::screen::*;
use akort_client::shadow::atlas::AGENT_EVENTS;
use gpui::TestAppContext;

const SEARCH: &str = "citation-search";
const CANCEL: &str = "citation-search-cancel";
const DISMISS: &str = "citation-search-dismiss";

#[gpui::test]
fn a_loaded_message_is_shown_at_once(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let mut screen = Screen::open(surface, LONG, cx);
        screen.jump(1_930);
        assert!(screen.has_row(1_930), "{surface:?}");
        assert!(!screen.shows(SEARCH));
        assert_eq!(screen.asked(), 0);
    }
}

#[gpui::test]
fn an_unloaded_message_is_paged_to_and_shown(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let mut screen = Screen::open(surface, LONG, cx);
        screen.scroll_to_messages();
        let release = screen.hold();
        let before = screen.visible();
        // Three pages before the 100 newest messages.
        screen.jump(1_780);
        assert!(screen.shows(SEARCH) && screen.shows(CANCEL), "{surface:?}");
        screen.assert_still(&before, "the search lies over the messages");
        screen.pump();
        release.send(()).unwrap();
        screen.pump_until("the quoted message", |s| s.has_row(1_780));
        assert!(!screen.shows(SEARCH), "{surface:?}");
        let top = screen
            .y("coordinator-thread")
            .or(screen.y("agent-chat-transcript"));
        let row = screen.row(1_780);
        let below = screen.y(&row).unwrap() - top.unwrap();
        assert!(
            below >= gpui::px(0.0) && below < gpui::px(60.0),
            "{surface:?}: {below:?}"
        );
        screen.settle();
        assert!(screen.has_row(1_780), "{surface:?}: it stays there");
    }
}

#[gpui::test]
fn a_message_the_thread_does_not_have_is_not_found(cx: &mut TestAppContext) {
    let small = paged_client::Thread {
        messages: 180,
        ..LONG
    };
    for surface in SURFACES {
        let mut screen = Screen::open(surface, small, cx);
        screen.jump(9_999);
        screen.pump_until("an answer", |s| s.shows("citation-not-found"));
        assert_eq!(screen.oldest(), 1);
        assert_eq!(screen.asked(), 2);
        screen.click(DISMISS);
        assert!(!screen.shows("citation-not-found"), "{surface:?}");
    }
}

#[gpui::test]
fn the_search_stops_after_twenty_pages(cx: &mut TestAppContext) {
    let mut screen = Screen::open(Surface::Inline, LONG, cx);
    screen.jump(3);
    screen.pump_until("the limit", |s| s.shows("citation-not-in-searched"));
    screen.settle();
    assert_eq!(screen.asked(), 20);
    assert_eq!(screen.loaded(), 1_100);
}

#[gpui::test]
fn a_refused_page_ends_the_search_until_retry(cx: &mut TestAppContext) {
    let mut screen = Screen::open(Surface::Inline, LONG, cx);
    screen.plan(Page::Refuse);
    screen.jump(1_780);
    screen.pump_until("the failure", |s| s.shows("citation-search-failed"));
    screen.settle();
    assert_eq!(screen.asked(), 1);
    screen.click("citation-search-retry");
    screen.pump_until("the quoted message", |s| s.has_row(1_780));
}

/// The page on its way still arrives, but no other one is asked for and nothing scrolls.
fn assert_ended(screen: &mut Screen, release: tokio::sync::oneshot::Sender<()>, case: &str) {
    let loaded_before = screen.loaded();
    let asked = screen.asked();
    release.send(()).unwrap();
    screen.pump_until("the released page", |s| s.loaded() > loaded_before);
    screen.settle();
    assert_eq!(screen.asked(), asked, "{case}");
    assert!(!screen.shows(SEARCH), "{case}");
    assert!(!screen.has_row(1_500), "{case}");
}

#[gpui::test]
fn cancel_ends_the_search(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let mut screen = Screen::open(surface, LONG, cx);
        screen.scroll_to_messages();
        let release = screen.hold();
        screen.jump(1_500);
        screen.pump();
        let before = screen.visible();
        screen.click(CANCEL);
        assert!(!screen.shows(SEARCH), "{surface:?}");
        assert_ended(&mut screen, release, "cancel");
        screen.assert_still(&before, "cancel");
    }
}

#[gpui::test]
fn another_thread_or_a_closed_chat_ends_the_search(cx: &mut TestAppContext) {
    for closes in [false, true] {
        let mut screen = Screen::open(Surface::Inline, LONG, cx);
        let release = screen.hold();
        screen.jump(1_500);
        screen.pump();
        screen.session.update(&mut screen.vcx, |s, cx| {
            if closes {
                s.back_to_tree(cx);
            } else {
                assert!(s.open_agent_inline_by_id(AGENT_EVENTS, cx));
            }
        });
        screen.vcx.run_until_parked();
        screen.settle();
        screen.open_inline();
        let asked = screen.asked();
        release.send(()).unwrap();
        screen.settle();
        assert_eq!(screen.asked(), asked, "closes: {closes}");
        assert!(!screen.shows(SEARCH), "closes: {closes}");
        assert!(!screen.has_row(1_500), "closes: {closes}");
    }
}

#[gpui::test]
fn a_new_jump_takes_the_place_of_the_search(cx: &mut TestAppContext) {
    let mut screen = Screen::open(Surface::Inline, LONG, cx);
    let release = screen.hold();
    screen.jump(1_500);
    screen.pump();
    screen.jump(1_930);
    assert!(screen.has_row(1_930));
    assert_ended(&mut screen, release, "a loaded message");
}

#[gpui::test]
fn the_window_that_was_clicked_jumps_and_the_other_stays(cx: &mut TestAppContext) {
    let quoting = paged_client::Thread {
        quote: Some((LONG.messages, 1_780)),
        ..LONG
    };
    for clicks_popout in [false, true] {
        let mut screen = Screen::open(Surface::Inline, quoting, cx);
        let (popout, _view) = screen.open_popout(cx);
        screen.settle();
        let mut windows = [screen.vcx.clone(), popout];
        if clicks_popout {
            windows.reverse();
        }
        let [clicked, other] = windows;
        screen.vcx = other.clone();
        let before = screen.visible();
        screen.vcx = clicked;
        let button = format!(
            "citation-jump-{}",
            message_id(screen.thread_id(), LONG.messages)
        );
        screen.click(&button);
        assert!(screen.shows(SEARCH), "popout: {clicks_popout}");
        screen.pump_until("the quoted message", |s| s.has_row(1_780));
        screen.vcx = other;
        screen.vcx.run_until_parked();
        assert!(!screen.shows(SEARCH));
        screen.assert_still(&before, "the window that was not clicked");
    }
}
