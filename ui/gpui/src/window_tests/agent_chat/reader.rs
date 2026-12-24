//! What a reader does inside a message outlives the message's element.

use std::sync::Arc;

use gpui::{Bounds, Pixels, SharedString, TestAppContext, point, px};

use super::test_chat::{Chat, Screen};
use crate::v1;
use akort_ui_chat::agent_chat::quote_active_assistant_selection;
use akort_ui_chat::agent_chat::selectable_text::active_selection;
use akort_ui_chat::chat_view::test_support::CodeBlock;
use akort_ui_session::composer::citations;
use akort_ui_session::test_support::scale::{row_id, thread_id};

const ROWS: usize = 120;
const LONG: &str = "The quoted sentence stands in a message of its own.";

fn row(screen: &mut Screen, ordinal: usize) -> Bounds<Pixels> {
    let name = format!("agent-chat-row-{}", row_id(0, ordinal));
    screen.bounds(&name).expect("the message is drawn")
}

/// Presses in the text of a message and drags to the right.
fn drag_in(screen: &mut Screen, ordinal: usize) -> gpui::Point<Pixels> {
    let row = row(screen, ordinal);
    // Below the author's name, right of the avatar.
    let start = point(row.left() + px(41.0), row.bottom() - px(8.0));
    screen.press(start);
    let end = point(start.x + px(160.0), start.y);
    screen.drag_to(end);
    end
}

fn selected(chat: &mut Chat) -> Option<String> {
    chat.app
        .vcx
        .update(|_, cx| active_selection(cx).and_then(|s| s.selected_text()))
}

fn is_dragging(chat: &mut Chat) -> bool {
    chat.app
        .vcx
        .update(|_, cx| active_selection(cx).is_some_and(|s| s.dragging))
}

#[gpui::test]
fn a_selection_outlives_its_row_and_quotes_the_same_text(cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    chat.put(ROWS - 1, LONG);
    let end = drag_in(&mut chat.inline, ROWS - 1);
    chat.inline.release(end);
    let text = selected(&mut chat).expect("a drag selects");
    assert!(LONG.starts_with(&text) && !text.is_empty());

    chat.inline.scroll(3000.0);
    assert_eq!(chat.inline.y(ROWS - 1), None);
    assert_eq!(selected(&mut chat).as_ref(), Some(&text));

    chat.app.vcx.update(|window, cx| {
        assert!(quote_active_assistant_selection(window, cx));
        let drafts = cx.global::<citations::ComposerCitationsState>();
        let quotes = drafts.citations_for_thread(&thread_id(0));
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].quoted_text, text);
        assert_eq!(quotes[0].source_item_id, row_id(0, ROWS - 1));
        assert_eq!(quotes[0].prefix, "");
    });
    assert_eq!(selected(&mut chat), None);
}

#[gpui::test]
fn a_drag_goes_on_while_its_row_is_scrolled_away(cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    chat.put(ROWS - 1, LONG);
    let end = drag_in(&mut chat.inline, ROWS - 1);
    chat.inline.scroll(3000.0);
    assert_eq!(chat.inline.y(ROWS - 1), None);
    assert!(is_dragging(&mut chat), "scrolling does not end the drag");

    // The text is below, so the pointer stands before its start.
    chat.inline.drag_to(end - point(px(0.0), px(50.0)));
    assert_eq!(selected(&mut chat), None);
    assert!(is_dragging(&mut chat));

    chat.inline.scroll(-9000.0);
    assert!(chat.inline.y(ROWS - 1).is_some());
    chat.inline.drag_to(end);
    assert!(selected(&mut chat).is_some_and(|text| LONG.starts_with(&text)));

    chat.inline.scroll(3000.0);
    chat.inline.release(end);
    assert!(!is_dragging(&mut chat), "a release anywhere ends it");
    assert!(selected(&mut chat).is_some());
}

#[gpui::test]
fn a_drag_above_the_screen_selects_to_the_end_of_its_text(cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    chat.put(60, LONG);
    chat.inline.show_row(60);
    let end = drag_in(&mut chat.inline, 60);
    chat.inline.scroll(-1500.0);
    assert_eq!(chat.inline.y(60), None);
    chat.inline.drag_to(end + point(px(0.0), px(20.0)));
    chat.inline.release(end);
    assert!(selected(&mut chat).is_some_and(|text| LONG.ends_with(&text)));
}

#[gpui::test]
fn windows_on_one_thread_do_not_share_a_selection(cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    chat.put(ROWS - 1, LONG);
    let mut popout = chat.pop_out(cx);
    let end = drag_in(&mut popout, ROWS - 1);
    popout.release(end);
    let holds = |screen: &mut Screen| {
        let view = screen.view(0);
        let selection = view.read_with(&screen.vcx, |view, _| view.selection().cloned());
        selection.is_some()
    };
    assert!(holds(&mut popout) && !holds(&mut chat.inline));

    let end = drag_in(&mut chat.inline, ROWS - 1);
    chat.inline.release(end);
    assert!(!holds(&mut popout) && holds(&mut chat.inline));

    chat.app.take_counts();
    let end = drag_in(&mut popout, ROWS - 1);
    popout.release(end);
    assert!(holds(&mut popout) && !holds(&mut chat.inline));
    // Of the main window only the panel, which shows that the old selection is gone.
    assert_eq!(chat.app.take_counts().renders[..5], [0, 0, 0, 1, 0]);
}

/// Scrolls a block sideways, then its row away and back.
fn assert_block_keeps_its_scroll(text: &str, cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    chat.put(ROWS - 1, text);
    let block = row(&mut chat.inline, ROWS - 1);
    let at = point(block.center().x, block.bottom() - px(14.0));
    let view = chat.inline.view(0);
    let offset = |chat: &mut Chat| {
        view.update(&mut chat.app.vcx, |view, _| {
            let item = SharedString::from(row_id(0, ROWS - 1));
            view.code_scroll(CodeBlock { item, block: 0 }).offset().x
        })
    };
    chat.inline.scroll_at(at, 0.0, 50.0);
    let moved = row(&mut chat.inline, ROWS - 1);
    assert_eq!(
        moved.top(),
        block.top() + px(50.0),
        "a vertical wheel moves the chat"
    );
    assert_eq!(moved.size, block.size);
    chat.inline.scroll_at(at, 0.0, -50.0);
    assert_eq!(offset(&mut chat), px(0.0));

    chat.inline.scroll_at(at, -200.0, 0.0);
    assert_eq!(offset(&mut chat), px(-200.0));
    chat.inline.scroll(3000.0);
    assert_eq!(chat.inline.y(ROWS - 1), None);
    chat.inline.scroll(-9000.0);
    assert!(chat.inline.y(ROWS - 1).is_some());
    assert_eq!(offset(&mut chat), px(-200.0));
}

#[gpui::test]
fn code_scrolled_sideways_stays_so_when_its_row_returns(cx: &mut TestAppContext) {
    let wide = "wide ".repeat(120);
    let code = format!("```rust\nlet a = 1;\nlet wide = \"{wide}\";\n```");
    assert_block_keeps_its_scroll(&code, cx);
    let diff = format!("```diff\n-let a = 1;\n+let wide = \"{wide}\";\n```");
    assert_block_keeps_its_scroll(&diff, cx);
}

#[gpui::test]
fn a_quote_opened_in_one_window_does_not_move_the_others(cx: &mut TestAppContext) {
    let mut chat = Chat::open(ROWS, cx);
    let citation = v1::MessageCitation {
        id: "assistant-quote-1".to_owned(),
        source_item_id: row_id(0, 3),
        quoted_text: "A long quote. ".repeat(80),
        ..Default::default()
    };
    chat.app.publish(|snapshot| {
        let transcript = Arc::make_mut(&mut snapshot.transcript);
        let mut item = transcript.get_mut(&row_id(0, 60)).expect("loaded");
        item.citations = vec![citation];
    });
    let mut popout = chat.pop_out(cx);
    popout.show_row(60);
    // Row 60 is measured and just above the pop-out's screen.
    popout.show_row(61);

    chat.inline.show_row(60);
    let quote = row(&mut chat.inline, 60);
    let toggle = point(quote.left() + px(70.0), quote.top() + px(38.0));
    let height = quote.size.height;
    chat.inline.press(toggle);
    chat.inline.release(toggle);
    assert!(row(&mut chat.inline, 60).size.height > height + px(40.0));

    let mut y = popout.y(61).expect("at the top of the pop-out");
    for _ in 0..10 {
        popout.scroll(20.0);
        let next = popout.y(61).expect("still on screen");
        assert_eq!(next, y + px(20.0));
        y = next;
    }
}
