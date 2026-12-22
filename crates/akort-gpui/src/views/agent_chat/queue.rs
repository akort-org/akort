//! Queued prompts and status banners docked above the composer.

use gpui::{Div, Stateful};

use super::*;
use crate::theme::radius;

/// Docks onto the composer's top edge, slightly narrower than the card below it.
pub(crate) fn queue_strip() -> Div {
    div()
        .mx(px(14.0))
        .flex()
        .flex_col()
        .min_w_0()
        .px(px(12.0))
        .py(px(4.0))
        .rounded_t(px(radius::INPUT))
        .bg(theme::NAV)
        .border_t_1()
        .border_l_1()
        .border_r_1()
        .border_color(theme::CARD_EDGE)
}

pub(crate) fn queue_heading(count: usize, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(8.0))
        .h(px(24.0))
        .child(components::icon("list-ordered", 13.0, theme::TERTIARY))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("{count} queued"),
            )
            .font_weight(FontWeight::MEDIUM),
        )
}

pub(crate) fn queue_row(idx: usize, label: String, dimmed: bool, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .min_h(px(30.0))
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                (idx + 1).to_string(),
            )
            .flex_none(),
        )
        .child(
            components::text(
                theme::size::CHROME + bump,
                if dimmed { theme::MUTED } else { theme::BODY },
                label,
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
}

pub(crate) fn queue_action(id: String, label: &'static str, bump: f32) -> Stateful<Div> {
    components::ghost_button(SharedString::from(id), label)
        .h(px(24.0))
        .px(px(6.0))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
}

pub(crate) fn queue_icon_action(
    id: String,
    icon: &'static str,
    tooltip: &'static str,
) -> Stateful<Div> {
    components::icon_button(SharedString::from(id), icon, false)
        .size(px(24.0))
        .tooltip(components::text_tooltip(tooltip))
}

pub(super) fn render_queue_strip(
    session: &DesktopSession,
    target: &AgentTarget,
    entries: &[QueueEntry],
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut rows = div()
        .id("agent-chat-queue-list")
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .max_h(px(if compact { 62.0 } else { 124.0 }))
        .overflow_y_scroll();

    for (idx, entry) in entries.iter().enumerate() {
        let base_label = entry
            .text
            .clone()
            .unwrap_or_else(|| format!("Queued message {}", idx + 1));
        let label = if entry.tentative {
            format!("{base_label} · sending")
        } else if entry.held {
            format!("{base_label} · held")
        } else {
            base_label.clone()
        };
        let mut row = queue_row(idx, label, entry.held || entry.tentative, bump);

        if !entry.tentative {
            let hold_id = entry.item_id.clone();
            let next_held = !entry.held;
            let hold_store = session.store.clone();
            let hold_rt = session.rt.clone();
            let steer_target = target.clone();
            let steer_item_id = entry.item_id.clone();
            let rm_id = entry.item_id.clone();
            let rm_store = session.store.clone();
            let rm_rt = session.rt.clone();
            let rm_thread_id = target.thread_id.clone();
            row = row.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        queue_action(
                            format!("agent-chat-q-hold-{idx}"),
                            if entry.held { "Release" } else { "Hold" },
                            bump,
                        )
                        .on_click(cx.listener(
                            move |_, _: &ClickEvent, _, _| {
                                let rpc =
                                    hold_store.edit_queue(&hold_id, QueueEdit::SetHeld(next_held));
                                hold_rt.spawn(rpc);
                            },
                        )),
                    )
                    .child(
                        queue_action(format!("agent-chat-q-steer-{idx}"), "Steer now", bump)
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                s.steer_queue_item(&steer_target, &steer_item_id, cx);
                            })),
                    )
                    .child(
                        queue_icon_action(format!("agent-chat-q-rm-{idx}"), "x", "Remove")
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                let rpc = rm_store.edit_queue(&rm_id, QueueEdit::Remove);
                                rm_rt.spawn(rpc);
                                s.push_undo_toast(
                                    "Removed queued prompt",
                                    "Undo",
                                    ToastUndoAction::RestoreQueueItem {
                                        thread_id: rm_thread_id.clone(),
                                        text: base_label.clone(),
                                    },
                                    cx,
                                );
                            })),
                    ),
            );
        }
        rows = rows.child(row);
    }

    queue_strip()
        .child(queue_heading(entries.len(), bump))
        .child(rows)
        .into_any_element()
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
                            s.last_error = None;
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
