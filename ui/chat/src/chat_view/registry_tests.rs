//! Which conversations stay open.

use gpui::{TestAppContext, WindowId};

use super::super::older_search::Search;
use super::super::state::CodeBlock;
use super::*;
use crate::agent_chat::citations::QuotedPlace;

const GAP: RowGap = |_, _, _| 0.0;

fn window(cx: &mut TestAppContext) -> WindowId {
    cx.add_empty_window()
        .update(|window, _| window.window_handle().window_id())
}

fn selection(thread_id: &str) -> ActiveAssistantSelection {
    ActiveAssistantSelection {
        thread_id: thread_id.to_owned(),
        source_item_id: "m-1".to_owned(),
        block_id: "b-0".to_owned(),
        full_text: "Selected words".into(),
        anchor_offset: 0,
        head_offset: 8,
        dragging: false,
    }
}

#[gpui::test]
fn visible_conversations_and_the_sixteen_visited_last_are_kept(cx: &mut TestAppContext) {
    let (main, popout) = (window(cx), window(cx));
    cx.update(|cx| {
        let pinned = open(Surface::Popout, popout, "pinned", GAP, cx);
        let first = open(Surface::Coordinator, main, "t-0", GAP, cx);
        for ix in 1..=16 {
            open(Surface::Coordinator, main, &format!("t-{ix}"), GAP, cx);
        }
        let again = open(Surface::Coordinator, main, "t-0", GAP, cx);
        assert_eq!(again, first, "sixteen others do not push it out");

        open(Surface::Coordinator, main, "t-17", GAP, cx);
        assert!(views_of("t-1", cx).is_empty(), "the oldest one goes");
        assert_eq!(views_of("t-2", cx).len(), 1);
        assert_eq!(open(Surface::Popout, popout, "pinned", GAP, cx), pinned);

        let inline = open(Surface::InlineAgent, main, "t-17", GAP, cx);
        assert_eq!(views_of("t-17", cx).len(), 2, "one view per surface");
        close(Surface::InlineAgent, main, cx);
        assert_eq!(open(Surface::InlineAgent, main, "t-17", GAP, cx), inline);
    });
}

#[gpui::test]
fn views_of_a_closed_window_go_when_another_one_opens(cx: &mut TestAppContext) {
    let main = window(cx);
    let popout = cx.add_empty_window();
    let id = popout.update(|window, _| window.window_handle().window_id());
    popout.update(|window, cx| {
        open(Surface::Popout, id, "gone", GAP, cx);
        window.remove_window();
    });
    cx.run_until_parked();
    cx.update(|cx| {
        open(Surface::Coordinator, main, "stays", GAP, cx);
        assert!(views_of("gone", cx).is_empty());
        assert_eq!(views_of("stays", cx).len(), 1);
    });
}

#[gpui::test]
fn one_conversation_holds_the_selection(cx: &mut TestAppContext) {
    let main = window(cx);
    cx.update(|cx| {
        let left = open(Surface::Coordinator, main, "left", GAP, cx);
        let right = open(Surface::InlineAgent, main, "right", GAP, cx);
        select(&left, Some(selection("left")), cx);
        select(&right, Some(selection("right")), cx);
        assert_eq!(left.read(cx).selection(), None);
        let (holder, held) = active_selection(cx).expect("a selection");
        assert_eq!(holder, right);
        assert_eq!(held.selected_text().as_deref(), Some("Selected"));
        select(&right, None, cx);
        assert!(active_selection(cx).is_none());
    });
}

#[gpui::test]
fn code_scroll_belongs_to_a_block_and_not_to_its_element(cx: &mut TestAppContext) {
    let main = window(cx);
    cx.update(|cx| {
        let view = open(Surface::Coordinator, main, "code", GAP, cx);
        let block = |block| CodeBlock {
            item: "m-1".into(),
            block,
        };
        let offset = gpui::point(gpui::px(-40.0), gpui::px(0.0));
        view.update(cx, |view, _| {
            view.code_scroll(block(0)).set_offset(offset);
            assert_eq!(view.code_scroll(block(0)).offset(), offset);
            assert_eq!(view.code_scroll(block(1)).offset(), gpui::Point::default());
        });
    });
}

#[gpui::test]
fn a_search_ends_when_its_conversation_leaves_the_surface(cx: &mut TestAppContext) {
    let (main, popout) = (window(cx), window(cx));
    cx.update(|cx| {
        let search = |view: &Entity<ChatView>, cx: &mut App| {
            view.update(cx, |view, _| {
                view.search = Some(Search::new(QuotedPlace {
                    item: "m-1".to_owned(),
                    offset: 0,
                }))
            });
        };
        let runs = |view: &Entity<ChatView>, cx: &App| view.read(cx).search.is_some();
        let elsewhere = open(Surface::Popout, popout, "t-1", GAP, cx);
        let view = open(Surface::Coordinator, main, "t-1", GAP, cx);
        search(&elsewhere, cx);
        search(&view, cx);
        open(Surface::Coordinator, main, "t-1", GAP, cx);
        assert!(runs(&view, cx), "the same thread");
        open(Surface::Coordinator, main, "t-2", GAP, cx);
        assert!(!runs(&view, cx), "another thread");
        open(Surface::Coordinator, main, "t-1", GAP, cx);
        search(&view, cx);
        close(Surface::Coordinator, main, cx);
        assert!(!runs(&view, cx), "closed");
        assert!(runs(&elsewhere, cx), "another surface goes on");
        assert!(is_shown("t-1", cx) && !is_shown("t-2", cx));
    });
}
