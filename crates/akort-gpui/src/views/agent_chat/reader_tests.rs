//! What a reader does inside a message outlives the message's element.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    Bounds, ElementId, Entity, MouseButton, Pixels, Render, StyledText, TestAppContext, point, px,
    size,
};

use super::selectable_text::active_selection;
use super::test_chat::{Chat, Screen};
use super::*;
use crate::views::chat_view::CodeBlock;
use crate::views::chat_view::registry::{self, Surface};
use crate::views::scale_support::{row_id, thread_id};
use crate::views::test_support::test_session;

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

/// Text with a link, above a message with every kind of block, both in one conversation.
struct RichView {
    session: Entity<DesktopSession>,
    clicked: Rc<RefCell<Vec<String>>>,
}

impl Render for RichView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = "See src/main.rs:12 now";
        let link = text.find("src/main.rs:12").unwrap();
        let clicked = Rc::clone(&self.clicked);
        let window_id = window.window_handle().window_id();
        let view = registry::open(Surface::Popout, window_id, "t-rich", |_, _, _| 0.0, cx);
        let linked = selectable_text::SelectableText::new(
            &view,
            ElementId::Name("test-link-selectable".into()),
            "t-rich",
            "item-link",
            "item-link:p:0",
            StyledText::new(text),
            text,
        )
        .with_links(
            vec![(link..link + 14, "src/main.rs:12".to_owned())],
            move |target, _, _| clicked.borrow_mut().push(target.to_owned()),
        );
        let blocks = "Check Cargo.toml:1 here.\n\n```rust\nlet x = 42;\n```\n\n```diff\n+let y = 7;\n-let y = 6;\n```\n\n| Col | Val |\n| --- | --- |\n| one | two |";
        let row = rich_text::BodyRow {
            view: &view,
            thread_id: "t-rich",
            item_key: "item-rich",
            is_selectable: true,
        };
        let body = self.session.update(cx, |session, cx| {
            let color = theme::BODY;
            rich_text::render_body_in_row(
                session, None, "rich-msg", row, blocks, color, 0.0, None, cx,
            )
        });
        let line = div()
            .w(px(320.0))
            .h(px(28.0))
            .text_size(px(14.0))
            .child(linked);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(line)
            .child(body)
    }
}

#[gpui::test]
fn a_click_opens_a_link_and_a_drag_over_it_selects(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    let clicked = Rc::new(RefCell::new(Vec::new()));
    let (_view, vcx) = cx.add_window_view({
        let clicked = Rc::clone(&clicked);
        move |_, _| RichView { session, clicked }
    });
    vcx.simulate_resize(size(px(800.0), px(600.0)));
    vcx.run_until_parked();
    let at = |x: f32| point(px(x), px(10.0));
    vcx.simulate_click(at(100.0), Default::default());
    vcx.run_until_parked();
    assert_eq!(*clicked.borrow(), ["src/main.rs:12"]);
    vcx.update(|_, cx| assert_eq!(active_selection(cx), None));

    vcx.simulate_mouse_down(at(4.0), MouseButton::Left, Default::default());
    vcx.simulate_mouse_move(at(140.0), Some(MouseButton::Left), Default::default());
    vcx.simulate_mouse_up(at(140.0), MouseButton::Left, Default::default());
    vcx.run_until_parked();
    assert_eq!(clicked.borrow().len(), 1);
    vcx.update(|_, cx| {
        let selection = active_selection(cx).expect("a drag selects");
        assert!(selection.selected_text().is_some());
    });
}
