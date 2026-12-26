//! Two-step removal of a queued prompt.

use gpui::{App, Global};

use super::*;

/// The queued prompt whose removal waits for a confirming click; at most one at a time.
#[derive(Default)]
struct RemovalToConfirm(Option<String>);

impl Global for RemovalToConfirm {}

pub(super) fn is_confirming_removal(item_id: &str, cx: &App) -> bool {
    cx.try_global::<RemovalToConfirm>()
        .is_some_and(|pending| pending.0.as_deref() == Some(item_id))
}

/// Asks for confirmation; it removes nothing by itself.
pub(super) fn remove_button(
    config: &QueueStripConfig,
    idx: usize,
    item_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let item_id = item_id.to_owned();
    icon_action(config.id("rm", idx), "x", "Remove").on_click(cx.listener(
        move |_, _: &ClickEvent, _, cx| {
            cx.set_global(RemovalToConfirm(Some(item_id.clone())));
            cx.notify();
        },
    ))
}

/// Replaces a row's actions; Keep sits where the x was, so a double click removes nothing.
pub(super) fn removal_confirmation(
    config: &QueueStripConfig,
    idx: usize,
    item_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let item_id = item_id.to_owned();
    let bump = config.bump;
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                "Can't be undone",
            )
            .flex_none()
            .pr(px(4.0)),
        )
        .child(
            action(config.id("rm-confirm", idx), "Remove", bump)
                .text_color(theme::DANGER)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.set_global(RemovalToConfirm(None));
                    s.remove_queue_item(&item_id, cx);
                    cx.notify();
                })),
        )
        .child(
            action(config.id("rm-keep", idx), "Keep", bump).on_click(cx.listener(
                |_, _: &ClickEvent, _, cx| {
                    cx.set_global(RemovalToConfirm(None));
                    cx.notify();
                },
            )),
        )
}
