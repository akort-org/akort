//! Inline editing of a queued prompt, at most one per surface and thread.

use std::collections::HashMap;

use gpui::{App, Entity, Global, Subscription, WindowId};

use super::*;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_session::session::{AgentPresentation, QueueItemBase};

/// The daemon cuts queue previews at this many bytes, on a character boundary.
const PREVIEW_LIMIT: usize = 4096;

/// False when `preview` may be cut short; saving an edit of it would lose the rest of the prompt.
fn is_whole_prompt(preview: &str) -> bool {
    preview.len() + char::MAX.len_utf8() <= PREVIEW_LIMIT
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

/// The open editor: the version it was opened on, and whether its save has no receipt yet.
struct QueueEditing {
    base: QueueItemBase,
    saving: bool,
    input: Entity<TextInput>,
    _submit: Subscription,
}

#[derive(Default)]
struct QueueEdits(HashMap<EditSurface, QueueEditing>);

impl Global for QueueEdits {}

fn edit_on<'a>(surface: &EditSurface, cx: &'a App) -> Option<&'a QueueEditing> {
    cx.try_global::<QueueEdits>()?.0.get(surface)
}

fn input_config(bump: f32) -> TextInputConfig {
    let mut config = TextInputConfig::single_line("Edit queued prompt…");
    config.font_size = theme::size::CHROME_SMALL + bump;
    config.line_height = 18.0 + bump;
    config
}

fn open(surface: EditSurface, base: QueueItemBase, bump: f32, cx: &mut Context<DesktopSession>) {
    close(&surface, cx);
    let input = text_input::input_for(&surface.input_key(&base.item_id), input_config(bump), cx);
    input.update(cx, |input, cx| input.sync_external(&base.preview, cx));
    let submit_surface = surface.clone();
    let submit = cx.subscribe(&input, move |s, _, event: &TextInputEvent, cx| {
        if *event == TextInputEvent::Submit {
            save(s, &submit_surface, cx);
        }
    });
    let editing = QueueEditing {
        base,
        saving: false,
        input,
        _submit: submit,
    };
    cx.default_global::<QueueEdits>().0.insert(surface, editing);
    cx.notify();
}

/// Drops the surface's open edit with its input; the caller repaints.
pub(super) fn close(surface: &EditSurface, cx: &mut App) {
    let edits = &mut cx.default_global::<QueueEdits>().0;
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
pub(super) fn drop_ended(session: &DesktopSession, cx: &mut App) {
    let Some(edits) = cx.try_global::<QueueEdits>().filter(|e| !e.0.is_empty()) else {
        return;
    };
    let windows = cx.windows();
    let is_open = |id: WindowId| windows.iter().any(|window| window.window_id() == id);
    let mut ended = Vec::new();
    for (surface, editing) in &edits.0 {
        let item_id = &editing.base.item_id;
        let is_queued = session.snapshot.queue.contains_key(item_id);
        if is_queued && surface.window_id.is_none_or(is_open) {
            continue;
        }
        if editing.input.read(cx).text() != editing.base.preview {
            tracing::warn!(%item_id, is_queued, "queue edit ended with unsaved text");
        }
        ended.push(surface.clone());
    }
    for surface in ended {
        close(&surface, cx);
    }
}

/// Saves the open editor over the version it was opened on; a changed prompt is never overwritten.
fn save(session: &mut DesktopSession, surface: &EditSurface, cx: &mut Context<DesktopSession>) {
    let Some(editing) = edit_on(surface, cx) else {
        tracing::warn!(?surface, "queue edit submitted without an open editor");
        return;
    };
    let (base, input) = (editing.base.clone(), editing.input.clone());
    let submitted = input.read(cx).text().to_owned();
    let text = submitted.trim().to_owned();
    if text.is_empty() {
        session.push_error_toast("A queued prompt can't be empty", None, cx);
        return;
    }
    if editing.saving || base.is_superseded(&session.store.snapshot()) {
        tracing::info!(
            item_id = %base.item_id,
            saving = editing.saving,
            "queue edit not saved: a save is running or the prompt changed"
        );
        cx.notify();
        return;
    }
    if let Some(editing) = cx.global_mut::<QueueEdits>().0.get_mut(surface) {
        editing.saving = true;
    }
    cx.notify();
    let (surface, saved) = (surface.clone(), text.clone());
    session.replace_queue_item(base.clone(), text, cx, move |_, receipt, cx| {
        let is_same = |editing: &QueueEditing| editing.input == input && editing.base == base;
        if !edit_on(&surface, cx).is_some_and(is_same) {
            return;
        }
        cx.notify();
        if receipt.is_some() && input.read(cx).text() == submitted {
            close(&surface, cx);
            return;
        }
        let Some(editing) = cx.global_mut::<QueueEdits>().0.get_mut(&surface) else {
            return;
        };
        editing.saving = false;
        if let Some(receipt) = receipt {
            editing.base.revision = receipt.result.map_or(receipt.revision, |r| r.revision);
            editing.base.preview = saved;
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
    let (surface, item_id, bump) = (config.surface.clone(), entry.item_id.clone(), config.bump);
    button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        let base =
            QueueItemBase::of(&s.snapshot, &item_id).filter(|base| is_whole_prompt(&base.preview));
        match base {
            Some(base) => open(surface.clone(), base, bump, cx),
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
    let superseded = !editing.saving && editing.base.is_superseded(&session.snapshot);
    let (saving, input) = (editing.saving, editing.input.clone());
    input.update(cx, |input, cx| {
        input.set_config(input_config(config.bump), cx);
    });

    let save_button = if saving {
        components::disabled_cta(
            SharedString::from(config.id("saving", idx)),
            "Saving…",
            "Waiting for the queue to answer",
        )
    } else if superseded {
        components::disabled_cta(
            SharedString::from(config.id("save-blocked", idx)),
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
        .py(px(5.0))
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
