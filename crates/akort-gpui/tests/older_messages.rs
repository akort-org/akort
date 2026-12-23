//! Loading older messages on every surface, against a host that serves a long thread page by page.

#[path = "older_messages/paged_client.rs"]
mod paged_client;
#[path = "older_messages/screen.rs"]
#[allow(dead_code)]
mod screen;

use gpui::TestAppContext;
use paged_client::{Page, Thread};
use screen::*;

const LOAD: &str = "older-messages-load";
const LOADING: &str = "older-messages-loading";
const FAILED: &str = "older-messages-failed";
const RETRY: &str = "older-messages-retry";

#[gpui::test]
fn scrolling_near_the_top_loads_one_page_and_moves_nothing(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let mut screen = Screen::open(surface, LONG, cx);
        screen.settle();
        assert_eq!(screen.asked(), 0, "{surface:?}: nobody scrolled");
        let oldest = screen.oldest();

        let release = screen.hold();
        screen.scroll_to_oldest();
        assert!(screen.shows(LOADING), "{surface:?}: from the scroll itself");
        screen.pump();
        for _ in 0..5 {
            screen.scroll(-90.0);
            screen.scroll(90.0);
            screen.pump();
        }
        assert_eq!(screen.asked(), 1, "{surface:?}: one arrival");

        screen.scroll(-260.0);
        let before = screen.visible();
        release.send(()).unwrap();
        screen.pump_until("older page", |s| s.oldest() < oldest);
        screen.assert_still(&before, "a page arrived");
        assert_eq!(screen.oldest(), oldest - LONG.page);
        screen.settle();
        screen.assert_still(&before, "later frames");
        assert_eq!(screen.asked(), 1, "{surface:?}: nobody scrolled again");

        screen.scroll_to_oldest();
        screen.pump_until("second page", |s| s.oldest() < oldest - LONG.page);
        assert_eq!(screen.asked(), 2, "{surface:?}: a new arrival");
    }
}

#[gpui::test]
fn the_button_loads_and_a_double_click_loads_once(cx: &mut TestAppContext) {
    // Unlike a scroll, a refused page leaves only the button.
    for surface in SURFACES {
        let mut screen = Screen::open(surface, LONG, cx);
        screen.plan(Page::Refuse);
        screen.scroll_to_oldest();
        screen.pump_until("failure", |s| s.shows(FAILED));
        let top = screen.y("older-messages").expect("the row");
        for _ in 0..8 {
            screen.scroll(-700.0);
            screen.scroll(700.0);
            screen.pump();
        }
        assert_eq!(screen.asked(), 1, "{surface:?}: scrolling does not retry");

        let release = screen.hold();
        let before = screen.visible();
        screen.click(RETRY);
        assert!(
            screen.shows(LOADING),
            "{surface:?}: before the runtime runs"
        );
        assert!(!screen.shows(FAILED) && !screen.shows(RETRY));
        assert_eq!(
            screen.y("older-messages"),
            Some(top),
            "the row stays as high"
        );
        screen.assert_still(&before, "loading");
        let at = screen.vcx.debug_bounds("older-messages").unwrap().center();
        screen.vcx.simulate_click(at, gpui::Modifiers::none());
        screen.pump();
        assert_eq!(screen.asked(), 2, "{surface:?}: one retry");
        let oldest = screen.oldest();
        release.send(()).unwrap();
        screen.pump_until("older page", |s| s.oldest() < oldest);
        screen.assert_still(&before, "at the very top");
        assert!(!screen.shows(FAILED));
    }
}

#[gpui::test]
fn a_load_that_dies_says_so_and_can_be_retried(cx: &mut TestAppContext) {
    let mut screen = Screen::open(Surface::Inline, LONG, cx);
    let oldest = screen.oldest();
    screen.plan(Page::Die);
    screen.scroll_to_oldest();
    screen.pump_until("failure", |s| s.shows(FAILED));
    assert_eq!(screen.oldest(), oldest);
    screen.click(RETRY);
    screen.pump_until("older page", |s| s.oldest() < oldest);
}

#[gpui::test]
fn two_surfaces_on_one_thread_share_a_load(cx: &mut TestAppContext) {
    let mut inline = Screen::open(Surface::Inline, LONG, cx);
    let (popout, _view) = inline.open_popout(cx);
    inline.settle();
    let main = inline.vcx.clone();
    let release = inline.hold();
    let oldest = inline.oldest();
    let mut kept = Vec::new();
    for window in [main, popout] {
        inline.vcx = window.clone();
        inline.scroll_to_oldest();
        assert!(inline.shows(LOADING));
        inline.pump();
        kept.push((window, inline.visible()));
    }
    assert_eq!(inline.asked(), 1);
    release.send(()).unwrap();
    inline.pump_until("older page", |s| s.oldest() < oldest);
    for (window, before) in kept {
        inline.vcx = window;
        inline.vcx.run_until_parked();
        inline.assert_still(&before, "both surfaces");
    }
    inline.settle();
    assert_eq!(inline.asked(), 1);
}

#[gpui::test]
fn a_short_thread_loads_until_it_fills_the_viewport(cx: &mut TestAppContext) {
    let short = Thread {
        newest: 1,
        page: 4,
        ..LONG
    };
    for surface in SURFACES {
        let mut screen = Screen::open(surface, short, cx);
        screen.settle();
        screen.settle();
        let asked = screen.asked();
        // The Coordinator's worker cards may fill the viewport without any older message.
        let least = usize::from(surface != Surface::Coordinator);
        assert!((least..=8).contains(&asked), "{surface:?}: {asked} pages");
        let top = screen.list().top();
        let row = screen.y("older-messages");
        assert!(
            row.is_none_or(|row| row <= top + gpui::px(24.0)),
            "{surface:?}: it fills the viewport, {row:?} in a list from {top:?}"
        );
        assert!(
            !screen.shows("jump-to-latest-message"),
            "{surface:?}: still at the end"
        );
        screen.settle();
        assert_eq!(screen.asked(), asked, "{surface:?}: and stops there");
    }
}

#[gpui::test]
fn messages_that_draw_nothing_do_not_load_the_whole_thread(cx: &mut TestAppContext) {
    let blank = Thread {
        newest: 1,
        page: 4,
        is_blank: true,
        ..LONG
    };
    let mut screen = Screen::open(Surface::Inline, blank, cx);
    for _ in 0..4 {
        screen.settle();
    }
    assert_eq!(screen.asked(), 5);
    assert!(screen.shows(LOAD), "the rest is left to the button");
}

#[gpui::test]
fn the_row_goes_with_the_first_message(cx: &mut TestAppContext) {
    let small = Thread {
        messages: 120,
        ..LONG
    };
    for surface in SURFACES {
        let mut screen = Screen::open(surface, small, cx);
        screen.scroll_to_oldest();
        let before = screen.visible();
        screen.pump_until("the first message", |s| s.oldest() == 1);
        screen.assert_still(&before, "the last page");
        screen.scroll_to_oldest();
        assert!(!screen.shows("older-messages"), "{surface:?}");
        screen.settle();
        assert_eq!(screen.asked(), 1);
    }
}

#[gpui::test]
fn a_sent_message_stays_one_row_while_a_page_arrives(cx: &mut TestAppContext) {
    let mut screen = Screen::open(Surface::Inline, LONG, cx);
    let target = screen.target.clone();
    screen.session.update(&mut screen.vcx, |s, cx| {
        akort_gpui::views::agent_chat::StagedComposerAttachment::submit_for_target(
            s, &target, "Hello", cx,
        );
    });
    screen.vcx.run_until_parked();
    let request = screen.session.read_with(&screen.vcx, |s, _| {
        let mut sent = s.outgoing_in(&target.thread_id);
        sent.next().expect("the sent message").request_id.clone()
    });
    let row = format!("outgoing-{request}");
    let y = screen.y(&row).expect("the sent message is drawn");
    let oldest = screen.oldest();
    let load = screen
        .session
        .read_with(&screen.vcx, |s, _| s.store.load_older(&target.thread_id));
    screen.rt.clone().block_on(load).expect("a page");
    screen.vcx.run_until_parked();
    assert!(screen.oldest() < oldest);
    if let Some(now) = screen.y(&row) {
        assert_eq!(now, y);
    }
    assert!(!screen.shows("jump-to-latest-message"), "still at the end");
}
