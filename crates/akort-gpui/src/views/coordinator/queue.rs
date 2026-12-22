//! Editable queue strip attached to the Coordinator composer.

use akort_client::QueueEdit;

use super::*;
use crate::session::ToastUndoAction;
use crate::views::agent_chat::queue as strip;

fn current_editing_queue_item(ui: Option<&Entity<CoordinatorUiState>>, cx: &App) -> Option<String> {
    if let Some(ui_entity) = ui {
        ui_entity.read(cx).editing_queue_item.clone()
    } else {
        cx.try_global::<CoordinatorComposerState>()
            .and_then(|s| s.editing_queue_fallback.clone())
    }
}

fn set_editing_queue_item(
    ui: Option<&Entity<CoordinatorUiState>>,
    item_id: Option<String>,
    cx: &mut App,
) {
    if let Some(ui_entity) = ui {
        ui_entity.update(cx, |s, cx| {
            s.editing_queue_item = item_id;
            cx.notify();
        });
    } else {
        cx.default_global::<CoordinatorComposerState>()
            .editing_queue_fallback = item_id;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_queue_section(
    session: &DesktopSession,
    target: &AgentTarget,
    entries: &[akort_client::QueueEntry],
    editor_open: bool,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui_clone = ui.cloned();
    let summary_row = strip::queue_heading(entries.len(), bump)
        .id("coordinator-queue-summary")
        .w_full()
        .cursor_pointer()
        .child(div().flex_1())
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                if editor_open { "Hide" } else { "Edit queue" },
            )
            .flex_none(),
        )
        .child(components::icon(
            if editor_open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            theme::TERTIARY,
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let next = !editor_open;
            s.queue_editor_open = next;
            if let Some(ui_entity) = &ui_clone {
                ui_entity.update(cx, |u, cx| {
                    u.queue_editor_open = next;
                    if !next {
                        u.editing_queue_item = None;
                    }
                    cx.notify();
                });
            }
            cx.notify();
        }));

    if !editor_open {
        return strip::queue_strip().child(summary_row).into_any_element();
    }

    let editing_id = current_editing_queue_item(ui, cx);

    let mut list = div()
        .id("coordinator-queue-list")
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .max_h(px(200.0))
        .overflow_y_scroll();

    for (idx, entry) in entries.iter().enumerate() {
        let label = entry
            .text
            .clone()
            .unwrap_or_else(|| queue_fallback_label(&entry.item_id, idx));
        let is_editing = editing_id.as_deref() == Some(entry.item_id.as_str());

        if is_editing {
            let edit_key = format!("queue-edit:{}", entry.item_id);
            let mut cfg = TextInputConfig::single_line("Edit queued prompt…");
            cfg.font_size = theme::size::CHROME_SMALL + bump;
            cfg.line_height = 18.0 + bump;
            let input_entity = text_input::input_for(&edit_key, cfg, cx);
            let entity_id = input_entity.entity_id();
            let needs_sub = cx
                .try_global::<CoordinatorComposerState>()
                .and_then(|s| s.queue_edit_subs.get(&edit_key))
                .is_none_or(|(id, _)| *id != entity_id);
            if needs_sub {
                input_entity.update(cx, |ti, cx| ti.sync_external(&label, cx));
                let item_id_sub = entry.item_id.clone();
                let ui_sub = ui.cloned();
                let sub = cx.subscribe(&input_entity, move |s, entity, ev: &TextInputEvent, cx| {
                    if *ev == TextInputEvent::Submit {
                        let next_text = entity.read(cx).text().trim().to_owned();
                        if !next_text.is_empty() {
                            let rpc = s
                                .store
                                .edit_queue(&item_id_sub, QueueEdit::Replace(next_text));
                            s.rt.spawn(rpc);
                        }
                        set_editing_queue_item(ui_sub.as_ref(), None, cx);
                        cx.notify();
                    }
                });
                cx.default_global::<CoordinatorComposerState>()
                    .queue_edit_subs
                    .insert(edit_key.clone(), (entity_id, sub));
            }
            let save_input = input_entity.clone();
            let save_item_id = entry.item_id.clone();
            let ui_save = ui.cloned();
            let ui_cancel = ui.cloned();

            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(theme::radius::BTN))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::BORDER_PRIMARY)
                    .child(div().flex_1().min_w_0().child(input_entity))
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("q-save-{idx}")),
                            "Save",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                let next_text = save_input.read(cx).text().trim().to_owned();
                                if !next_text.is_empty() {
                                    let rpc = s
                                        .store
                                        .edit_queue(&save_item_id, QueueEdit::Replace(next_text));
                                    s.rt.spawn(rpc);
                                }
                                set_editing_queue_item(ui_save.as_ref(), None, cx);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("q-cancel-{idx}")),
                            "Cancel",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(
                            move |_, _: &ClickEvent, _, cx| {
                                set_editing_queue_item(ui_cancel.as_ref(), None, cx);
                                cx.notify();
                            },
                        )),
                    ),
            );
            continue;
        }

        let item_id_hold = entry.item_id.clone();
        let next_held = !entry.held;
        let item_id_rm = entry.item_id.clone();
        let rm_thread_id = target.thread_id.clone();
        let rm_text = label.clone();
        let store_hold = session.store.clone();
        let rt_hold = session.rt.clone();
        let store_rm = session.store.clone();
        let rt_rm = session.rt.clone();
        let steer_target = target.clone();
        let steer_item_id = entry.item_id.clone();
        let edit_item_id = entry.item_id.clone();
        let edit_seed_text = label.clone();
        let ui_edit = ui.cloned();

        let mut actions = div().flex_none().flex().flex_row().items_center();

        if entries.len() > 1 {
            if idx > 0 {
                let up_id = entry.item_id.clone();
                let before_id = entries[idx - 1].item_id.clone();
                let store_up = session.store.clone();
                let rt_up = session.rt.clone();
                actions = actions.child(
                    strip::queue_icon_action(format!("q-up-{idx}"), "arrow-up", "Move up")
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                            let rpc = store_up
                                .edit_queue(&up_id, QueueEdit::MoveBefore(Some(before_id.clone())));
                            rt_up.spawn(rpc);
                        })),
                );
            }
            if idx + 1 < entries.len() {
                let down_id = entry.item_id.clone();
                let before_after_next = entries.get(idx + 2).map(|e| e.item_id.clone());
                let store_down = session.store.clone();
                let rt_down = session.rt.clone();
                actions = actions.child(
                    strip::queue_icon_action(format!("q-down-{idx}"), "arrow-down", "Move down")
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                            let rpc = store_down.edit_queue(
                                &down_id,
                                QueueEdit::MoveBefore(before_after_next.clone()),
                            );
                            rt_down.spawn(rpc);
                        })),
                );
            }
        }

        actions = actions
            .child(
                strip::queue_action(format!("q-edit-{idx}"), "Edit", bump).on_click(cx.listener(
                    move |_, _: &ClickEvent, _, cx| {
                        let edit_key = format!("queue-edit:{edit_item_id}");
                        let input = text_input::input_for(
                            &edit_key,
                            TextInputConfig::single_line("Edit queued prompt…"),
                            cx,
                        );
                        input.update(cx, |ti, cx| ti.sync_external(&edit_seed_text, cx));
                        set_editing_queue_item(ui_edit.as_ref(), Some(edit_item_id.clone()), cx);
                        cx.notify();
                    },
                )),
            )
            .child(
                strip::queue_action(
                    format!("q-hold-{idx}"),
                    if entry.held { "Release" } else { "Hold" },
                    bump,
                )
                .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                    let rpc = store_hold.edit_queue(&item_id_hold, QueueEdit::SetHeld(next_held));
                    rt_hold.spawn(rpc);
                })),
            )
            .child(
                strip::queue_action(format!("q-steer-{idx}"), "Steer now", bump).on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.steer_queue_item(&steer_target, &steer_item_id, cx);
                    }),
                ),
            )
            .child(
                strip::queue_icon_action(format!("q-rm-{idx}"), "x", "Remove").on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let rpc = store_rm.edit_queue(&item_id_rm, QueueEdit::Remove);
                        rt_rm.spawn(rpc);
                        s.push_undo_toast(
                            "Removed queued prompt",
                            "Undo",
                            ToastUndoAction::RestoreQueueItem {
                                thread_id: rm_thread_id.clone(),
                                text: rm_text.clone(),
                            },
                            cx,
                        );
                    }),
                ),
            );

        let text = if entry.held {
            format!("{label} · held")
        } else {
            label
        };
        list = list.child(strip::queue_row(idx, text, entry.held, bump).child(actions));
    }

    strip::queue_strip()
        .child(summary_row)
        .child(list)
        .into_any_element()
}

fn queue_fallback_label(item_id: &str, idx: usize) -> String {
    match item_id {
        "queue-001" => "Add a fallback marker test".to_owned(),
        "queue-002" => "Summarize Batch 3 when all leads finish".to_owned(),
        _ => format!("Queued message {}", idx + 1),
    }
}
