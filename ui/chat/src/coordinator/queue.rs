//! Editable queue strip attached to the Coordinator composer.

use akort_client::QueueEdit;

use super::*;
use crate::agent_chat::queue as strip;
use akort_ui_session::session::QueueItemBase;

/// The daemon cuts queue previews at this many bytes, on a character boundary.
const PREVIEW_LIMIT: usize = 4096;

/// False when `preview` may be cut short; saving an edit of it would lose the rest of the prompt.
fn is_whole_prompt(preview: &str) -> bool {
    preview.len() + char::MAX.len_utf8() <= PREVIEW_LIMIT
}

/// The open editor: the version it was opened on, and whether its save has no receipt yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueEditing {
    base: QueueItemBase,
    saving: bool,
}

fn current_editing_queue_item(
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &App,
) -> Option<QueueEditing> {
    if let Some(ui_entity) = ui {
        ui_entity.read(cx).editing_queue_item.clone()
    } else {
        cx.try_global::<CoordinatorComposerState>()
            .and_then(|s| s.editing_queue_fallback.clone())
    }
}

fn set_editing_queue_item(
    ui: Option<&Entity<CoordinatorUiState>>,
    editing: Option<QueueEditing>,
    cx: &mut App,
) {
    if let Some(ui_entity) = ui {
        ui_entity.update(cx, |s, cx| {
            s.editing_queue_item = editing;
            cx.notify();
        });
    } else {
        cx.default_global::<CoordinatorComposerState>()
            .editing_queue_fallback = editing;
    }
}

/// Saves the open editor over the version it was opened on; a changed prompt is never overwritten.
fn save_queue_edit(
    session: &mut DesktopSession,
    input: &Entity<TextInput>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) {
    let submitted = input.read(cx).text().to_owned();
    let text = submitted.trim().to_owned();
    if text.is_empty() {
        session.push_error_toast("A queued prompt can't be empty", None, cx);
        return;
    }
    let Some(editing) = current_editing_queue_item(ui, cx) else {
        return;
    };
    if editing.saving || editing.base.is_superseded(&session.store.snapshot()) {
        cx.notify();
        return;
    }
    let base = editing.base.clone();
    set_editing_queue_item(
        ui,
        Some(QueueEditing {
            saving: true,
            ..editing
        }),
        cx,
    );
    let (input, ui, saved) = (input.clone(), ui.cloned(), text.clone());
    session.replace_queue_item(base.clone(), text, cx, move |_, receipt, cx| {
        let editing = current_editing_queue_item(ui.as_ref(), cx);
        if editing.is_none_or(|editing| editing.base != base) {
            return;
        }
        let next = match receipt {
            Some(_) if input.read(cx).text() == submitted => None,
            Some(receipt) => Some(QueueItemBase {
                revision: receipt.result.map_or(receipt.revision, |r| r.revision),
                preview: saved,
                ..base
            }),
            None => Some(base),
        };
        let next = next.map(|base| QueueEditing {
            base,
            saving: false,
        });
        set_editing_queue_item(ui.as_ref(), next, cx);
    });
}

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

    let editing = current_editing_queue_item(ui, cx);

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
            .unwrap_or_else(|| format!("Queued message {}", idx + 1));
        if let Some(editing) = editing
            .as_ref()
            .filter(|editing| editing.base.item_id == entry.item_id)
        {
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
                input_entity.update(cx, |ti, cx| ti.sync_external(&editing.base.preview, cx));
                let ui_sub = ui.cloned();
                let sub = cx.subscribe(&input_entity, move |s, entity, ev: &TextInputEvent, cx| {
                    if *ev == TextInputEvent::Submit {
                        save_queue_edit(s, &entity, ui_sub.as_ref(), cx);
                    }
                });
                cx.default_global::<CoordinatorComposerState>()
                    .queue_edit_subs
                    .insert(edit_key.clone(), (entity_id, sub));
            }
            let save_input = input_entity.clone();
            let ui_save = ui.cloned();
            let ui_cancel = ui.cloned();

            let superseded = !editing.saving && editing.base.is_superseded(&session.snapshot);
            let save = if editing.saving {
                components::disabled_cta("q-saving", "Saving…", "Waiting for the queue to answer")
            } else if superseded {
                components::disabled_cta("q-save-blocked", "Save", "This prompt has changed")
            } else {
                components::secondary_button(SharedString::from(format!("q-save-{idx}")), "Save")
                    .debug_selector(move || format!("q-save-{idx}"))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        save_queue_edit(s, &save_input, ui_save.as_ref(), cx);
                    }))
            };
            let cancel = components::secondary_button(
                SharedString::from(format!("q-cancel-{idx}")),
                "Cancel",
            )
            .h(px(22.0))
            .px(px(8.0))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                set_editing_queue_item(ui_cancel.as_ref(), None, cx);
                cx.notify();
            }));
            let editor = div()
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
                .child(
                    div()
                        .debug_selector(move || format!("q-input-{idx}"))
                        .flex_1()
                        .min_w_0()
                        .child(input_entity),
                )
                .child(save.h(px(22.0)).px(px(8.0)))
                .child(cancel);
            let notice = superseded.then(|| {
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    "This prompt changed while you were editing, so your text wasn't saved. \
                     Copy it, then cancel and edit the new version.",
                )
                .debug_selector(move || format!("q-changed-{idx}"))
                .px(px(8.0))
                .py(px(4.0))
            });
            list = list.child(editor).children(notice);
            continue;
        }

        let text = if entry.held {
            format!("{label} · held")
        } else {
            label
        };
        if strip::is_confirming_removal(&entry.item_id, cx) {
            let confirm = strip::removal_confirmation("q", idx, &entry.item_id, bump, cx);
            list = list.child(strip::queue_row(idx, text, entry.held, bump).child(confirm));
            continue;
        }

        let item_id_hold = entry.item_id.clone();
        let next_held = !entry.held;
        let steer_target = target.clone();
        let steer_item_id = entry.item_id.clone();
        let edit_item_id = entry.item_id.clone();
        let ui_edit = ui.cloned();

        let mut actions = div().flex_none().flex().flex_row().items_center();

        if entries.len() > 1 {
            if idx > 0 {
                let up_id = entry.item_id.clone();
                let before_id = entries[idx - 1].item_id.clone();
                actions = actions.child(
                    strip::queue_icon_action(format!("q-up-{idx}"), "arrow-up", "Move up")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            let edit = QueueEdit::MoveBefore(Some(before_id.clone()));
                            s.edit_queue_item(&up_id, edit, cx, |_, _| {});
                        })),
                );
            }
            if idx + 1 < entries.len() {
                let down_id = entry.item_id.clone();
                let before_after_next = entries.get(idx + 2).map(|e| e.item_id.clone());
                actions = actions.child(
                    strip::queue_icon_action(format!("q-down-{idx}"), "arrow-down", "Move down")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            let edit = QueueEdit::MoveBefore(before_after_next.clone());
                            s.edit_queue_item(&down_id, edit, cx, |_, _| {});
                        })),
                );
            }
        }

        let edit = strip::queue_action(format!("q-edit-{idx}"), "Edit", bump);
        let edit = if entry.text.as_deref().is_some_and(is_whole_prompt) {
            edit.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let base = QueueItemBase::of(&s.snapshot, &edit_item_id)
                    .filter(|base| is_whole_prompt(&base.preview));
                let Some(base) = base else {
                    s.push_error_toast("This prompt changed; try again", None, cx);
                    return;
                };
                let input = text_input::input_for(
                    &format!("queue-edit:{edit_item_id}"),
                    TextInputConfig::single_line("Edit queued prompt…"),
                    cx,
                );
                input.update(cx, |ti, cx| ti.sync_external(&base.preview, cx));
                let editing = QueueEditing {
                    base,
                    saving: false,
                };
                set_editing_queue_item(ui_edit.as_ref(), Some(editing), cx);
                cx.notify();
            }))
        } else {
            edit.text_color(theme::DISABLED)
                .cursor_not_allowed()
                .tooltip(components::text_tooltip(
                    "Only part of this prompt is available here, so it can't be edited",
                ))
        };
        actions = actions
            .child(edit)
            .child(
                strip::queue_action(
                    format!("q-hold-{idx}"),
                    if entry.held { "Release" } else { "Hold" },
                    bump,
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let edit = QueueEdit::SetHeld(next_held);
                    s.edit_queue_item(&item_id_hold, edit, cx, |_, _| {});
                })),
            )
            .child(
                strip::queue_action(format!("q-steer-{idx}"), "Steer now", bump).on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.steer_queue_item(&steer_target, &steer_item_id, cx);
                    }),
                ),
            )
            .child(strip::remove_button("q", idx, &entry.item_id, cx));

        list = list.child(strip::queue_row(idx, text, entry.held, bump).child(actions));
    }

    strip::queue_strip()
        .child(summary_row)
        .child(list)
        .into_any_element()
}
