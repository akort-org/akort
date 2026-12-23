//! The text fields of the project page; one set is shared by every project and filled from its draft.

use gpui::{App, Context, Entity, EntityId};

use super::draft::{self, ProjectSettingsDraft, draft_for_session, mutate_draft};
use super::folders;
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InputSlot {
    FaviconPath = 0,
    Emoji = 1,
    Monogram = 2,
    FolderName = 3,
    FolderPath = 4,
}

const INPUT_SLOTS: [InputSlot; 5] = [
    InputSlot::FaviconPath,
    InputSlot::Emoji,
    InputSlot::Monogram,
    InputSlot::FolderName,
    InputSlot::FolderPath,
];

const INPUT_SPECS: [(&str, &str, bool, f32, bool); 5] = [
    (
        "project-settings-favicon-path",
        "public/favicon.svg (blank = auto-detect)",
        true,
        theme::size::CHROME_SMALL,
        false,
    ),
    (
        "project-settings-emoji-input",
        "🚀",
        false,
        theme::size::CHROME,
        false,
    ),
    (
        "project-settings-monogram-input",
        "Up to 3 chars (e.g. AK)",
        false,
        theme::size::CHROME,
        false,
    ),
    (
        "project-settings-folder-name-input",
        "Display name (optional)",
        false,
        theme::size::CHROME_SMALL,
        true,
    ),
    (
        "project-settings-folder-path-input",
        "/absolute/path/to/repo",
        true,
        theme::size::CHROME_SMALL,
        true,
    ),
];

pub(crate) fn page_input(slot: InputSlot, cx: &mut App) -> Entity<TextInput> {
    let (key, placeholder, monospace, font_size, submit_on_enter) = INPUT_SPECS[slot as usize];
    let cfg = TextInputConfig {
        monospace,
        font_size,
        line_height: 18.0,
        submit_on_enter,
        ..TextInputConfig::single_line(placeholder)
    };
    input_for(key, cfg, cx)
}

fn text_of(draft: &ProjectSettingsDraft, slot: InputSlot) -> &str {
    match slot {
        InputSlot::FaviconPath => &draft.favicon_path,
        InputSlot::Emoji => &draft.emoji,
        InputSlot::Monogram => &draft.monogram,
        InputSlot::FolderName => &draft.new_folder_name,
        InputSlot::FolderPath => &draft.new_folder_path,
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
        let subscription = cx.subscribe(&input, move |_, input, event, cx| {
            on_input(session_id, slot, &input, event, cx);
        });
        draft::keep_subscription(session_id, slot, input_id, subscription, cx);
    }
}

fn on_input(
    session_id: EntityId,
    slot: InputSlot,
    input: &Entity<TextInput>,
    event: &TextInputEvent,
    cx: &mut Context<DesktopSession>,
) {
    match event {
        TextInputEvent::Change(text) => {
            let current = draft_for_session(session_id, cx);
            if current.saving {
                input.update(cx, |i, cx| i.sync_external(text_of(&current, slot), cx));
                return;
            }
            let mut next = text.clone();
            if slot == InputSlot::Monogram {
                next = text.chars().take(3).collect();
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
                }
                d.error = None;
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
