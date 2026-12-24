//! A press inside a message opens its links or selects its text.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{ElementId, Entity, MouseButton, Render, StyledText, TestAppContext, point, px, size};

use super::selectable_text::active_selection;
use super::*;
use crate::chat_view::registry::{self, Surface};
use akort_ui_session::test_support::test_session;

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
