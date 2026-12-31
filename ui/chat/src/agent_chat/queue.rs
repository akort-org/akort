//! The agent chat's queue strip, and the status banners above its composer.

use super::*;
use crate::thread_chat::queue::{EditSurface, QueueStripConfig, render_queue_strip};
use akort_ui_kit::theme::radius;

pub(super) fn render_queue_section(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let config = QueueStripConfig {
        target,
        surface: EditSurface::agent(presentation, window_id, &target.thread_id),
        list_id: "agent-chat-queue-list",
        id_prefix: "agent-chat-q",
        max_height: if compact { 62.0 } else { 124.0 },
        reorder: false,
        collapse: None,
        bump,
    };
    render_queue_strip(session, config, cx)
}

pub(super) fn render_status_banner(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if let Some(error) = session.last_error.as_ref() {
        return Some(
            div()
                .id("agent-chat-error-banner")
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(7.0))
                .rounded(px(radius::INPUT))
                .bg(theme::STATUS_RED)
                .border_1()
                .border_color(theme::DANGER.alpha(0.45))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.0))
                        .child(div().flex_none().pt(px(1.0)).child(components::icon(
                            "circle-x",
                            14.0,
                            theme::DANGER,
                        )))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                                .line_height(px(17.0 + bump))
                                .text_color(theme::INK)
                                .child(error.clone()),
                        ),
                )
                .child(
                    div()
                        .id("agent-chat-error-dismiss")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(radius::CHIP))
                        .hover(|s| s.bg(theme::RAISED))
                        .cursor_pointer()
                        .child(components::icon("x", 12.0, theme::MUTED))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.clear_last_error();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    }

    if let Some(notice) = session.status_notice.as_ref() {
        return Some(
            div()
                .id("agent-chat-notice-banner")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(radius::INPUT))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .child(components::icon("info", 13.0, theme::MUTED))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                notice.clone(),
                            )
                            .min_w_0()
                            .truncate(),
                        ),
                )
                .child(
                    div()
                        .id("agent-chat-notice-dismiss")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(radius::CHIP))
                        .hover(|s| s.bg(theme::RAISED))
                        .cursor_pointer()
                        .child(components::icon("x", 12.0, theme::MUTED))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.clear_status_notice(cx);
                        })),
                )
                .into_any_element(),
        );
    }

    None
}
