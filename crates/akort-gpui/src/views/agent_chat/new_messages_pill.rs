//! The pill that takes a reader who scrolled away back to the newest messages.

use super::*;

pub(crate) fn render_new_messages_pill(
    scroll_key: &str,
    unread_count: usize,
    bump: f32,
    on_jump: impl Fn(&mut App) + 'static,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = if unread_count > 0 {
        format!("{unread_count} new")
    } else {
        "New messages".to_owned()
    };
    div()
        .id(SharedString::from(format!("jump-bottom-{scroll_key}")))
        .debug_selector(|| "jump-to-latest-message".to_owned())
        .absolute()
        .bottom(px(12.0))
        .right(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::MENU)
        .border_1()
        .border_color(theme::LIP)
        .shadow_md()
        .hover(|s| s.bg(theme::PALETTE).border_color(theme::HOVER_EDGE))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("arrow-down", 12.0, theme::MUTED))
        .child(label)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            on_jump(cx);
            cx.notify();
        }))
        .into_any_element()
}
