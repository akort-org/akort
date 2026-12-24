//! Rows an agent chat reads and builds per action, inline and detached, at two sizes of the thread.

use gpui::TestAppContext;

use super::test_chat::Chat;
use akort_ui_kit::scale_counters::{Rows, Surface};
use akort_ui_session::test_support::scale::{coordinator_id, put_row};

/// Most one-line rows that fit in the chat and the list's overdraw.
const VISIBLE_AND_OVERDRAW: usize = 24;

/// The work of one action; the detached chat of thread 0 is the only one on screen when `detached`.
fn work(rows: usize, detached: bool, cx: &mut TestAppContext) -> Vec<(&'static str, Rows)> {
    let mut chat = Chat::open(rows, cx);
    let mut screens = Vec::new();
    if detached {
        chat.app.act(|session, cx| session.back_to_tree(cx));
        chat.app.take_counts();
        screens.push(chat.pop_out(cx));
    }
    let mut steps = Vec::new();
    let mut step = |chat: &mut Chat, name| {
        steps.push((name, chat.app.take_counts().rows(Surface::AgentChat)));
    };
    step(&mut chat, "opened");
    chat.put(rows - 1, "A longer streamed answer");
    step(&mut chat, "changed row");
    chat.put(rows, "One more row");
    step(&mut chat, "appended row");
    if !detached {
        chat.open_agent(&coordinator_id(1));
        step(&mut chat, "thread switch");
        chat.open_agent(&coordinator_id(0));
        step(&mut chat, "switch back");
    }
    chat.app
        .publish(|snapshot| put_row(snapshot, 1, 0, "In another thread".to_owned()));
    step(&mut chat, "other thread");
    for (name, counts) in &steps {
        let surface = if detached { "detached" } else { "inline" };
        println!(
            "| {rows} | {surface} | {name} | {} / {} |",
            counts.built, counts.visited
        );
        assert!(counts.built <= VISIBLE_AND_OVERDRAW, "{name}: {counts:?}");
        assert!(counts.visited <= 4, "{name}: {counts:?}");
    }
    assert!(steps[0].1.built > 0);
    steps
}

#[gpui::test]
fn an_inline_chat_does_the_same_work_at_any_size(cx: &mut TestAppContext) {
    let small = work(1_000, false, cx);
    assert_eq!(small, work(100_000, false, cx));
}

#[gpui::test]
fn a_detached_chat_does_the_same_work_at_any_size(cx: &mut TestAppContext) {
    let small = work(1_000, true, cx);
    assert_eq!(small, work(100_000, true, cx));
}
