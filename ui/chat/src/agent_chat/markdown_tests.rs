//! Markdown as a reader meets it: drawn, clicked, selected and copied.

use std::time::Duration;

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, Pixels, Point, Render, TestAppContext,
    VisualTestContext, point, px, size,
};

use super::selectable_text::{active_selection, copy_active_selection};
use super::*;
use crate::chat_view::registry::{self, Surface};
use akort_ui_session::test_support::test_session;

/// One message by itself, in a conversation or, like a doc, outside of any.
struct Message {
    session: Entity<DesktopSession>,
    text: &'static str,
    is_inert: bool,
}

impl Render for Message {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_id = window.window_handle().window_id();
        let view = registry::open(Surface::Popout, window_id, "t-md", |_, _, _| 0.0, cx);
        let row = rich_text::BodyRow {
            view: &view,
            thread_id: "t-md",
            item_key: "item-md",
        };
        let (text, color, is_inert) = (self.text, theme::BODY, self.is_inert);
        let body = self.session.update(cx, |session, cx| {
            if is_inert {
                return rich_text::render_inert_rich_body("msg", text, color, 0.0, cx);
            }
            rich_text::render_body_in_row(session, None, "msg", row, text, color, 0.0, None, cx)
        });
        div().size_full().child(body)
    }
}

fn show<'a>(
    text: &'static str,
    is_inert: bool,
    cx: &'a mut TestAppContext,
) -> &'a mut VisualTestContext {
    let session = test_session(cx, true);
    let (_, vcx) = cx.add_window_view(|_, _| Message {
        session,
        text,
        is_inert,
    });
    vcx.simulate_resize(size(px(800.0), px(600.0)));
    vcx.run_until_parked();
    vcx
}

fn text_start(bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(bounds.left() + px(4.0), bounds.center().y)
}

fn click(at: Point<Pixels>, vcx: &mut VisualTestContext) {
    vcx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();
    vcx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();
}

fn clipboard(vcx: &mut VisualTestContext) -> Option<String> {
    vcx.read_from_clipboard().and_then(|item| item.text())
}

#[gpui::test]
fn a_single_line_is_drawn_as_what_it_is(cx: &mut TestAppContext) {
    for (text, drawn) in [
        ("# Title", "rich-heading-msg-0"),
        ("- item", "rich-item-msg-0"),
        ("> quote", "rich-quote-msg-0"),
        ("---", "rich-rule-msg-0"),
        ("**bold**", "rich-paragraph-msg-0"),
        ("[a](https://b.c)", "rich-paragraph-msg-0"),
        ("https://b.c", "rich-paragraph-msg-0"),
    ] {
        let vcx = show(text, false, cx);
        assert!(vcx.debug_bounds(drawn).is_some(), "{text}");
        assert!(vcx.debug_bounds("rich-plain-msg").is_none(), "{text}");
    }
    let vcx = show("Plain words, 2 * 3 and snake_case.", false, cx);
    assert!(vcx.debug_bounds("rich-plain-msg").is_some());
    assert!(vcx.debug_bounds("rich-paragraph-msg-0").is_none());
}

#[gpui::test]
fn a_web_link_says_where_it_leads_and_opens_there(cx: &mut TestAppContext) {
    let vcx = show("[a long label](https://b.c/d)", false, cx);
    let words = vcx.debug_bounds("rich-paragraph-msg-0").expect("drawn");
    let at = text_start(words);
    vcx.simulate_mouse_move(at, None, Modifiers::none());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("tooltip:https://b.c/d").is_some());
    let beside = point(px(700.0), px(500.0));
    vcx.simulate_mouse_move(beside, None, Modifiers::none());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("tooltip:https://b.c/d").is_none());
    assert_eq!(vcx.opened_url(), None);
    click(at, vcx);
    assert_eq!(vcx.opened_url().as_deref(), Some("https://b.c/d"));
}

#[gpui::test]
fn a_web_link_opens_from_a_doc_too(cx: &mut TestAppContext) {
    let vcx = show("See https://b.c/doc for more.", true, cx);
    let words = vcx.debug_bounds("rich-paragraph-msg-0").expect("drawn");
    click(point(words.left() + px(70.0), words.center().y), vcx);
    assert_eq!(vcx.opened_url().as_deref(), Some("https://b.c/doc"));
}

#[gpui::test]
fn no_other_scheme_opens(cx: &mut TestAppContext) {
    let vcx = show("[a long label](javascript:alert(1))", false, cx);
    let words = vcx.debug_bounds("rich-plain-msg").expect("words only");
    for x in [4.0, 60.0, 120.0, 200.0] {
        click(point(words.left() + px(x), words.center().y), vcx);
    }
    assert_eq!(vcx.opened_url(), None);
    vcx.update(|_, cx| {
        akort_ui_kit::markdown::open_web_link("javascript:alert(1)", cx);
        akort_ui_kit::markdown::open_web_link("file:///etc/passwd", cx);
    });
    assert_eq!(vcx.opened_url(), None);
}

#[gpui::test]
fn a_drag_over_three_code_lines_copies_three(cx: &mut TestAppContext) {
    let vcx = show(
        "```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\n```",
        false,
        cx,
    );
    let lines = vcx.debug_bounds("rich-code-lines-msg-0").expect("drawn");
    let start = point(lines.left() + px(11.0), lines.top() + px(12.0));
    let end = point(lines.left() + px(500.0), lines.bottom() - px(12.0));
    vcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
    vcx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(active_selection(cx).is_some());
        assert!(copy_active_selection(cx));
    });
    let copied = clipboard(vcx);
    assert_eq!(
        copied.as_deref(),
        Some("let a = 1;\nlet b = 2;\nlet c = 3;")
    );
}

#[gpui::test]
fn copy_takes_the_whole_block_and_says_so_for_two_seconds(cx: &mut TestAppContext) {
    for (text, copy, copied, source) in [
        (
            "```rust\nlet a = 1;\n\nlet b = 2;\n```",
            "copy-code-msg-0:Copy",
            "copy-code-msg-0:Copied",
            "let a = 1;\n\nlet b = 2;",
        ),
        (
            "```diff\n-a\n+b\n```",
            "copy-diff-msg-0:Copy",
            "copy-diff-msg-0:Copied",
            "-a\n+b",
        ),
    ] {
        let vcx = show(text, false, cx);
        let button = vcx.debug_bounds(copy).expect("a Copy button");
        click(button.center(), vcx);
        assert_eq!(clipboard(vcx).as_deref(), Some(source));
        assert!(vcx.debug_bounds(copied).is_some());
        vcx.executor().advance_clock(Duration::from_millis(1_900));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds(copied).is_some());
        vcx.executor().advance_clock(Duration::from_millis(200));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds(copied).is_none());
        assert!(vcx.debug_bounds(copy).is_some());
    }
}
