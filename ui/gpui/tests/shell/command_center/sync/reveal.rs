//! A reveal, frame by frame.

use akort_gpui::views::needs_you::{focused_request_id, inbox_scroll};
use gpui::{Pixels, px};

use super::super::{put_questions, quiet};
use super::drawn::Readable;

const LAST: &str = "question-19";

/// The inbox after one frame.
#[derive(Debug, Clone, PartialEq)]
struct Inbox {
    /// The reveal still waits for a frame.
    waits: bool,
    scrolled: Pixels,
    chosen: Option<String>,
}

#[test]
fn a_reveal_happens_once_over_two_frames() {
    let mut window = Readable::open("a reveal over two frames");
    window.app.edit(quiet);
    window.app.edit(|next| put_questions(next, 20));
    window.app.open_inbox_page();
    let session = window.app.session.clone();
    let look = move |window: &mut gpui::Window, cx: &mut gpui::App| Inbox {
        chosen: focused_request_id(window, cx),
        waits: session.read(cx).center.reveal_request.is_some(),
        scrolled: session.update(cx, |_, cx| inbox_scroll(cx).offset().y),
    };

    let card = format!("inbox-card-{LAST}");
    let is_in_view = |window: &mut Readable| {
        let session = window.app.session.clone();
        let view = session.update(&mut window.app.vcx, |_, cx| inbox_scroll(cx).bounds());
        let card = window.app.bounds(&card);
        card.top() >= view.top() && card.bottom() <= view.bottom()
    };
    assert!(!is_in_view(&mut window), "it is far below");
    let states = window.states_of(look.clone(), |app| {
        app.act(|s, cx| s.open_request(LAST, cx));
    });
    let [before, first, second, later @ ..] = states.as_slice() else {
        panic!("two frames: {states:?}");
    };
    assert!(before.waits && before.scrolled == px(0.0), "{states:?}");
    assert!(
        !first.waits,
        "the first frame uses the reveal up: {states:?}"
    );
    assert!(first.scrolled < px(0.0), "and scrolls: {states:?}");
    assert_eq!(second.chosen.as_deref(), Some(LAST), "{states:?}");
    assert!(later.iter().all(|state| state == second), "{states:?}");
    assert!(is_in_view(&mut window));

    window.app.press("k");
    let states = window.states_of(look, |app| {
        app.act(|_, cx| cx.notify());
        app.act(|_, cx| cx.notify());
    });
    assert!(states.len() > 2, "two more frames: {states:?}");
    let is_kept = |state: &Inbox| state.chosen.as_deref() == Some("question-18");
    assert!(states.iter().all(is_kept), "not pulled back: {states:?}");
    window.close();
}
