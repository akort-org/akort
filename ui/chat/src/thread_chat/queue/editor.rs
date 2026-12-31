//! Inline editing of a queued prompt, at most one per surface and thread.

use std::collections::HashMap;

use gpui::{App, Entity, Global, Subscription, WindowId};

use super::*;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_session::session::{AgentPresentation, Failure, QueueItemBase};

/// The daemon cuts queue previews at this many bytes, on a character boundary.
const PREVIEW_LIMIT: usize = 4096;
const EDITOR_PAD_Y: f32 = 5.0;

/// False when `preview` may be cut short; saving an edit of it would lose the rest of the prompt.
fn is_whole_prompt(preview: &str) -> bool {
    preview.len() + char::MAX.len_utf8() <= PREVIEW_LIMIT
}

/// What the daemon keeps of `text` as its preview.
fn preview_of(text: &str) -> &str {
    &text[..text.floor_char_boundary(PREVIEW_LIMIT)]
}

/// One thread's strip in one place; a thread shown twice has an editor of its own in each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EditSurface {
    input_prefix: String,
    window_id: Option<WindowId>,
    thread_id: String,
}

impl EditSurface {
    pub(crate) fn coordinator(thread_id: &str) -> Self {
        Self {
            input_prefix: "queue-edit".to_owned(),
            window_id: None,
            thread_id: thread_id.to_owned(),
        }
    }

    pub(crate) fn agent(
        presentation: AgentPresentation,
        window_id: Option<WindowId>,
        thread_id: &str,
    ) -> Self {
        Self {
            input_prefix: format!("agent-queue-edit:{presentation:?}:{window_id:?}"),
            window_id,
            thread_id: thread_id.to_owned(),
        }
    }

    fn input_key(&self, item_id: &str) -> String {
        format!("{}:{item_id}", self.input_prefix)
    }
}

/// The open editor and the version of the prompt it was opened on.
struct QueueEditing {
    /// Tells it from an editor opened later on the same prompt, which can have the same input.
    id: u64,
    base: QueueItemBase,
    /// What the input held for `base`; its text differs once there is something to save.
    original: String,
    /// The text of a save that has no receipt yet.
    saving: Option<String>,
    input: Entity<TextInput>,
    _submit: Subscription,
}

#[derive(Default)]
struct QueueEdits {
    open: HashMap<EditSurface, QueueEditing>,
    last_id: u64,
}

impl Global for QueueEdits {}

fn edit_on<'a>(surface: &EditSurface, cx: &'a App) -> Option<&'a QueueEditing> {
    cx.try_global::<QueueEdits>()?.open.get(surface)
}

/// At most as tall as the list, so that the whole editor is in view.
fn input_config(max_height: f32, bump: f32) -> TextInputConfig {
    let mut config = TextInputConfig::composer("Edit queued prompt…");
    config.font_size = theme::size::CHROME_SMALL + bump;
    config.line_height = 18.0 + bump;
    let fitting = ((max_height - 2.0 * (EDITOR_PAD_Y + 1.0)) / config.line_height) as usize;
    config.max_lines = fitting.clamp(1, config.max_lines);
    config
}

fn open(
    surface: EditSurface,
    base: QueueItemBase,
    config: TextInputConfig,
    cx: &mut Context<DesktopSession>,
) {
    close(&surface, cx);
    let input = text_input::input_for(&surface.input_key(&base.item_id), config, cx);
    let original = input.update(cx, |input, cx| {
        input.sync_external(&base.preview, cx);
        input.text().to_owned()
    });
    let submit_surface = surface.clone();
    let submit = cx.subscribe(&input, move |s, _, event: &TextInputEvent, cx| {
        if *event == TextInputEvent::Submit {
            save(s, &submit_surface, cx);
        }
    });
    let edits = cx.default_global::<QueueEdits>();
    edits.last_id += 1;
    let editing = QueueEditing {
        id: edits.last_id,
        base,
        original,
        saving: None,
        input,
        _submit: submit,
    };
    edits.open.insert(surface, editing);
    cx.notify();
}

/// Drops the surface's open edit with its input; the caller repaints.
pub(super) fn close(surface: &EditSurface, cx: &mut App) {
    let edits = &mut cx.default_global::<QueueEdits>().open;
    let Some(closed) = edits.remove(surface) else {
        return;
    };
    let key = surface.input_key(&closed.base.item_id);
    // Inputs are pruned by prefix, which must not take the input of another open edit along.
    let is_shared = edits
        .iter()
        .any(|(other, editing)| other.input_key(&editing.base.item_id).starts_with(&key));
    if !is_shared {
        text_input::prune_text_inputs(&key, None, cx);
    }
}

/// Closes the edits whose prompt left the queue or whose window is gone.
pub(super) fn drop_ended(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(edits) = cx.try_global::<QueueEdits>() else {
        return;
    };
    let is_open = |id| cx.windows().iter().any(|window| window.window_id() == id);
    let mut ended = Vec::new();
    for (surface, editing) in &edits.open {
        let item_id = &editing.base.item_id;
        let is_queued = session.snapshot.queue.contains_key(item_id);
        if is_queued && surface.window_id.is_none_or(is_open) {
            continue;
        }
        // The outcome of a running save is reported by its receipt.
        let kept = editing.saving.as_ref().unwrap_or(&editing.original);
        let is_unsaved = editing.input.read(cx).text() != kept;
        if is_unsaved {
            tracing::warn!(%item_id, is_queued, "queue edit ended with unsaved text");
        }
        ended.push((surface.clone(), is_unsaved && !is_queued));
    }
    for (surface, tell) in ended {
        close(&surface, cx);
        if tell {
            let session = cx.entity();
            cx.defer(move |cx| {
                session.update(cx, |session, cx| {
                    let reason = "The prompt already left the queue".into();
                    session.push_error_toast("Your edit wasn't saved", Some(reason), cx);
                });
            });
        }
    }
}

/// Saves the open editor over the version it was opened on; a changed prompt is never overwritten.
fn save(session: &mut DesktopSession, surface: &EditSurface, cx: &mut Context<DesktopSession>) {
    let Some(editing) = edit_on(surface, cx) else {
        tracing::warn!(?surface, "queue edit submitted without an open editor");
        return;
    };
    let (id, base, input) = (editing.id, editing.base.clone(), editing.input.clone());
    let text = input.read(cx).text().to_owned();
    if text.trim().is_empty() {
        session.report_failure(
            Failure::input("A queued prompt can't be empty").with_toast(),
            cx,
        );
        return;
    }
    let saving = editing.saving.is_some();
    if saving || base.is_superseded(&session.store.snapshot()) {
        tracing::info!(
            item_id = %base.item_id,
            saving,
            "queue edit not saved: a save is running or the prompt changed"
        );
        cx.notify();
        return;
    }
    let is_unchanged = text == editing.original;
    cx.notify();
    if is_unchanged {
        close(surface, cx);
        return;
    }
    if let Some(editing) = cx.global_mut::<QueueEdits>().open.get_mut(surface) {
        editing.saving = Some(text.clone());
    }
    let surface = surface.clone();
    session.replace_queue_item(base, text.clone(), cx, move |_, receipt, cx| {
        if edit_on(&surface, cx).is_none_or(|editing| editing.id != id) {
            return;
        }
        cx.notify();
        if receipt.is_some() && input.read(cx).text() == text {
            close(&surface, cx);
            return;
        }
        let Some(editing) = cx.global_mut::<QueueEdits>().open.get_mut(&surface) else {
            return;
        };
        editing.saving = None;
        if let Some(receipt) = receipt {
            editing.base.revision = receipt.result.map_or(receipt.revision, |r| r.revision);
            editing.base.preview = preview_of(&text).to_owned();
            editing.original = text;
        }
    });
}

pub(super) fn edit_button(
    config: &QueueStripConfig,
    entry: &QueueEntry,
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let button = action(config.id("edit", idx), "Edit", config.bump);
    if !entry.text.as_deref().is_some_and(is_whole_prompt) {
        return button
            .text_color(theme::DISABLED)
            .cursor_not_allowed()
            .tooltip(components::text_tooltip(
                "Only part of this prompt is available here, so it can't be edited",
            ));
    }
    let (surface, item_id) = (config.surface.clone(), entry.item_id.clone());
    let input = input_config(config.max_height, config.bump);
    button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        let base =
            QueueItemBase::of(&s.snapshot, &item_id).filter(|base| is_whole_prompt(&base.preview));
        match base {
            Some(base) => open(surface.clone(), base, input.clone(), cx),
            None => {
                s.push_error_toast("This prompt changed; try again", None, cx);
            }
        }
    }))
}

/// The editor in place of the row, when this surface is editing `item_id`.
pub(super) fn render(
    session: &DesktopSession,
    config: &QueueStripConfig,
    item_id: &str,
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let editing = edit_on(&config.surface, cx).filter(|e| e.base.item_id == item_id)?;
    let saving = editing.saving.is_some();
    let superseded = !saving && editing.base.is_superseded(&session.snapshot);
    let input = editing.input.clone();
    input.update(cx, |input, cx| {
        input.set_config(input_config(config.max_height, config.bump), cx);
    });

    let save_button = if saving {
        components::disabled_cta(
            SharedString::from(format!("{}-saving", config.id_prefix)),
            "Saving…",
            "Waiting for the queue to answer",
        )
    } else if superseded {
        components::disabled_cta(
            SharedString::from(format!("{}-save-blocked", config.id_prefix)),
            "Save",
            "This prompt has changed",
        )
    } else {
        let surface = config.surface.clone();
        editor_button(config.id("save", idx), "Save").on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                save(s, &surface, cx);
            },
        ))
    };
    let surface = config.surface.clone();
    let cancel = editor_button(config.id("cancel", idx), "Cancel").on_click(cx.listener(
        move |_, _: &ClickEvent, _, cx| {
            close(&surface, cx);
            cx.notify();
        },
    ));
    let input_id = config.id("input", idx);
    let editor = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(8.0))
        .py(px(EDITOR_PAD_Y))
        .rounded(px(radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::BORDER_PRIMARY)
        .child(
            div()
                .debug_selector(move || input_id)
                .flex_1()
                .min_w_0()
                .child(input),
        )
        .child(save_button.h(px(22.0)).px(px(8.0)))
        .child(cancel.h(px(22.0)).px(px(8.0)));
    let changed_id = config.id("changed", idx);
    let notice = superseded.then(|| {
        components::text(
            theme::size::CHROME_SMALL + config.bump,
            theme::BODY,
            "This prompt changed while you were editing, so your text wasn't saved. \
             Copy it, then cancel and edit the new version.",
        )
        .debug_selector(move || changed_id)
        .px(px(8.0))
        .py(px(4.0))
    });
    Some(
        div()
            .flex_none()
            .w_full()
            .min_w_0()
            .child(editor)
            .children(notice)
            .into_any_element(),
    )
}

fn editor_button(id: String, label: &'static str) -> Stateful<Div> {
    components::secondary_button(SharedString::from(id.clone()), label).debug_selector(move || id)
}

#[cfg(test)]
mod tests;
