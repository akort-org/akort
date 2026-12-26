//! One queued prompt: its text and actions, or the editor or question that takes their place.

use super::*;

pub(super) fn render(
    session: &DesktopSession,
    config: &QueueStripConfig,
    entries: &[QueueEntry],
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let entry = &entries[idx];
    let bump = config.bump;
    if let Some(editor) = editor::render(session, config, &entry.item_id, idx, cx) {
        return editor;
    }
    let mut label = entry
        .text
        .clone()
        .unwrap_or_else(|| format!("Queued message {}", idx + 1));
    if entry.tentative {
        label.push_str(" · sending");
    } else if entry.held {
        label.push_str(" · held");
    }
    let controls = if entry.tentative {
        None
    } else if removal::is_confirming_removal(&entry.item_id, cx) {
        Some(removal::removal_confirmation(
            config,
            idx,
            &entry.item_id,
            cx,
        ))
    } else {
        Some(actions(config, entries, idx, cx))
    };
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
                if entry.held || entry.tentative {
                    theme::MUTED
                } else {
                    theme::BODY
                },
                label,
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .children(controls)
        .into_any_element()
}

fn actions(
    config: &QueueStripConfig,
    entries: &[QueueEntry],
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let entry = &entries[idx];
    let bump = config.bump;
    let hold_id = entry.item_id.clone();
    let next_held = !entry.held;
    let steer_target = config.target.clone();
    let steer_id = entry.item_id.clone();
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .children(config.reorder.then(|| arrows(config, entries, idx, cx)))
        .child(editor::edit_button(config, entry, idx, cx))
        .child(
            action(
                config.id("hold", idx),
                if entry.held { "Release" } else { "Hold" },
                bump,
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.edit_queue_item(&hold_id, QueueEdit::SetHeld(next_held), cx, |_, _| {});
            })),
        )
        .child(
            action(config.id("steer", idx), "Steer now", bump).on_click(cx.listener(
                move |s, _: &ClickEvent, _, cx| {
                    s.steer_queue_item(&steer_target, &steer_id, cx);
                },
            )),
        )
        .child(removal::remove_button(config, idx, &entry.item_id, cx))
}

/// Moves among confirmed prompts only; the host has no place for one that is still being sent.
fn arrows(
    config: &QueueStripConfig,
    entries: &[QueueEntry],
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let confirmed = |idx: usize| {
        let entry = entries.get(idx).filter(|entry| !entry.tentative);
        entry.map(|entry| entry.item_id.clone())
    };
    let arrow = |control: &str, icon, tooltip, before: Option<String>| {
        let item_id = entries[idx].item_id.clone();
        icon_action(config.id(control, idx), icon, tooltip).on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                let edit = QueueEdit::MoveBefore(before.clone());
                s.edit_queue_item(&item_id, edit, cx, |_, _| {});
            },
        ))
    };
    let above = idx.checked_sub(1).and_then(confirmed);
    let up = above.map(|above| arrow("up", "arrow-up", "Move up", Some(above)));
    let down =
        confirmed(idx + 1).map(|_| arrow("down", "arrow-down", "Move down", confirmed(idx + 2)));
    div().flex().flex_row().children(up).children(down)
}
