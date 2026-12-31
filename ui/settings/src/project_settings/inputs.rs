//! The text fields of the project page; one set is shared by every project and filled from its draft.

use gpui::{
    App, ClickEvent, Context, Div, Entity, EntityId, Focusable as _, InteractiveElement,
    ParentElement, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_proto::MAX_ICON_MONOGRAM_CHARS;

use super::draft::{self, ProjectSettingsDraft, draft_for_session, mutate_draft};
use super::folders;
use super::memory;
use akort_ui_kit::form::row;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum InputSlot {
    FaviconPath = 0,
    Emoji = 1,
    Monogram = 2,
    FolderName = 3,
    FolderPath = 4,
    Name = 5,
    MemoryMax = 6,
    MemoryHigh = 7,
}

const INPUT_SLOTS: [InputSlot; 8] = [
    InputSlot::FaviconPath,
    InputSlot::Emoji,
    InputSlot::Monogram,
    InputSlot::FolderName,
    InputSlot::FolderPath,
    InputSlot::Name,
    InputSlot::MemoryMax,
    InputSlot::MemoryHigh,
];

/// Field id, placeholder, and whether Enter submits, in slot order.
const INPUT_SPECS: [(&str, &str, bool); 8] = [
    ("project-settings-favicon-path", "public/favicon.svg", false),
    ("project-settings-emoji-input", "🚀", false),
    ("project-settings-monogram-input", "AK", false),
    (
        "project-settings-folder-name-input",
        "Display name (optional)",
        true,
    ),
    ("project-settings-folder-path-input", "Folder path", true),
    ("project-settings-name-input", "Project name", false),
    ("project-settings-memory-max-input", "No limit", false),
    ("project-settings-memory-high-input", "Optional", false),
];

fn page_input(slot: InputSlot, cx: &mut App) -> Entity<TextInput> {
    let (key, placeholder, submit_on_enter) = INPUT_SPECS[slot as usize];
    let cfg = TextInputConfig {
        font_size: theme::size::NODE_TITLE,
        line_height: 18.0,
        submit_on_enter,
        ..TextInputConfig::single_line(placeholder)
    };
    input_for(key, cfg, cx)
}

/// The framed field of `slot`; a wrong value gets a red edge.
pub(super) fn field(
    slot: InputSlot,
    wrong: bool,
    saving: bool,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let input = page_input(slot, cx);
    let focus = input.focus_handle(cx);
    let id = INPUT_SPECS[slot as usize].0;
    let frame = row()
        .id(id)
        .debug_selector(move || id.to_owned())
        .track_focus(&focus)
        .min_h(px(32.0))
        .px(px(12.0))
        .rounded(px(theme::radius::BTN))
        .bg(theme::NAV)
        .border_1()
        .border_color(if wrong { theme::DANGER } else { theme::EDGE })
        .child(div().flex_1().min_w_0().child(input));
    if saving {
        return frame.opacity(0.55).cursor_not_allowed();
    }
    frame
        .cursor_text()
        .focus(|s| s.border_color(theme::FOCUS))
        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            window.focus(&focus, cx);
        }))
}

fn text_of(draft: &ProjectSettingsDraft, slot: InputSlot) -> &str {
    match slot {
        InputSlot::FaviconPath => &draft.favicon_path,
        InputSlot::Emoji => &draft.emoji,
        InputSlot::Monogram => &draft.monogram,
        InputSlot::FolderName => &draft.new_folder_name,
        InputSlot::FolderPath => &draft.new_folder_path,
        InputSlot::Name => &draft.name,
        InputSlot::MemoryMax => &draft.memory_max,
        InputSlot::MemoryHigh => &draft.memory_high,
    }
}

/// Puts the draft on screen back into the fields.
pub(super) fn fill(session_id: EntityId, cx: &mut Context<DesktopSession>) {
    let draft = draft_for_session(session_id, cx);
    for slot in INPUT_SLOTS {
        page_input(slot, cx).update(cx, |i, cx| i.sync_external(text_of(&draft, slot), cx));
    }
}

/// Routes what is typed into the draft of the project on screen.
pub(super) fn bind(session_id: EntityId, cx: &mut Context<DesktopSession>) {
    for slot in INPUT_SLOTS {
        let input = page_input(slot, cx);
        let input_id = input.entity_id();
        if draft::is_bound(session_id, slot, input_id, cx) {
            continue;
        }
        let subscription = cx.subscribe(&input, move |session, input, event, cx| {
            on_input(session, session_id, slot, &input, event, cx);
        });
        draft::keep_subscription(session_id, slot, input_id, subscription, cx);
    }
}

fn on_input(
    session: &DesktopSession,
    session_id: EntityId,
    slot: InputSlot,
    input: &Entity<TextInput>,
    event: &TextInputEvent,
    cx: &mut Context<DesktopSession>,
) {
    match event {
        TextInputEvent::Change(text) => {
            let current = draft_for_session(session_id, cx);
            let locked = current.saving
                || (matches!(slot, InputSlot::MemoryMax | InputSlot::MemoryHigh)
                    && memory::is_slot_disabled(session, &current, slot));
            if locked {
                input.update(cx, |i, cx| i.sync_external(text_of(&current, slot), cx));
                return;
            }
            let mut next = text.clone();
            if slot == InputSlot::Monogram {
                next = text.chars().take(MAX_ICON_MONOGRAM_CHARS).collect();
                if next != *text {
                    input.update(cx, |i, cx| i.sync_external(&next, cx));
                }
            }
            mutate_draft(session_id, cx, |d| {
                match slot {
                    InputSlot::FaviconPath => d.favicon_path = next,
                    InputSlot::Emoji => d.emoji = next,
                    InputSlot::Monogram => d.monogram = next,
                    InputSlot::FolderName => d.new_folder_name = next,
                    InputSlot::FolderPath => d.new_folder_path = next,
                    InputSlot::Name => d.name = next,
                    InputSlot::MemoryMax => d.memory_max = next,
                    InputSlot::MemoryHigh => d.memory_high = next,
                }
                d.error = None;
                d.folder_error = None;
            });
            cx.notify();
        }
        TextInputEvent::Submit | TextInputEvent::SecondarySubmit
            if matches!(slot, InputSlot::FolderName | InputSlot::FolderPath) =>
        {
            folders::add_draft_folder(session_id, cx);
        }
        _ => {}
    }
}
