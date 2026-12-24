//! The folders of a project page: the list, and a row that adds one.

use akort_proto::MAX_TRACKED_FOLDERS;
use gpui::{
    AnyElement, ClickEvent, Context, Div, EntityId, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, px,
};

pub use akort_proto::{normalize_folder_path, normalize_tracked_folder_name};

use super::inputs::{self, InputSlot, field};
use super::patch::plain_error;
use super::{ProjectSettingsDraft, draft_for_session, editable, mutate_draft};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::form::{col, row, rows_card};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const NAME_W: f32 = 140.0;

/// The folder to add, or why the host would not take it next to `existing`.
pub fn validate_candidate_folder(
    existing: &[v1::TrackedFolder],
    raw_name: &str,
    raw_path: &str,
) -> Result<v1::TrackedFolder, String> {
    let typed = v1::TrackedFolder {
        path: raw_path.trim().to_owned(),
        name: normalize_tracked_folder_name(raw_path, raw_name),
    };
    akort_proto::validate_tracked_folder(&typed).map_err(|error| plain_error(&error))?;
    let folder = v1::TrackedFolder {
        path: normalize_folder_path(&typed.path),
        ..typed
    };
    if existing
        .iter()
        .any(|known| normalize_folder_path(&known.path) == folder.path)
    {
        return Err("This folder is already in the list.".to_owned());
    }
    let mut all = existing.to_vec();
    all.push(folder.clone());
    akort_proto::validate_tracked_folders(&all).map_err(|error| plain_error(&error))?;
    Ok(folder)
}

pub(super) fn add_draft_folder(session_id: EntityId, cx: &mut Context<DesktopSession>) {
    let draft = draft_for_session(session_id, cx);
    let checked = validate_candidate_folder(
        &draft.tracked_folders,
        &draft.new_folder_name,
        &draft.new_folder_path,
    );
    mutate_draft(session_id, cx, |d| match checked {
        Ok(folder) => {
            d.tracked_folders.push(folder);
            d.new_folder_name.clear();
            d.new_folder_path.clear();
            d.error = None;
            d.folder_error = None;
        }
        Err(problem) => d.folder_error = Some(problem),
    });
    inputs::fill(session_id, cx);
    cx.notify();
}

fn folder_row(
    idx: usize,
    folder: &v1::TrackedFolder,
    saving: bool,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let name = components::title(
        theme::size::NODE_TITLE + bump,
        normalize_tracked_folder_name(&folder.path, &folder.name),
    )
    .truncate();
    let path = components::mono(
        theme::size::MONO_COUNTER + bump,
        theme::MUTED,
        folder.path.clone(),
    )
    .truncate();
    let text = if narrow {
        col().gap(px(2.0)).child(name).child(path)
    } else {
        row()
            .gap(px(12.0))
            .child(name.flex_none().w(px(NAME_W)))
            .child(path.flex_1().min_w_0())
    };
    let remove_id = SharedString::from(format!("project-settings-folder-remove-{idx}"));
    let selector = remove_id.clone();
    let remove = components::icon_button(remove_id, "x", false)
        .debug_selector(move || selector.to_string())
        .tooltip(components::text_tooltip("Remove folder"));
    row()
        .debug_selector(move || format!("project-settings-folder-row-{idx}"))
        .gap(px(12.0))
        .min_h(px(44.0))
        .pl(px(16.0))
        .pr(px(9.0))
        .py(px(6.0))
        .child(components::icon("folder-git-2", 14.0, theme::ACCENT))
        .child(text.flex_1())
        .child(editable(remove, saving, cx, move |d| {
            if idx < d.tracked_folders.len() {
                d.tracked_folders.remove(idx);
                d.folder_error = None;
            }
        }))
}

fn add_row(
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    const ADD: &str = "project-settings-folder-add";
    let session_id = cx.entity_id();
    let saving = draft.saving;
    let wrong = draft.folder_error.is_some();
    let name = field(InputSlot::FolderName, false, saving, cx);
    let path = field(InputSlot::FolderPath, wrong, saving, cx);
    let add = if saving {
        components::disabled_cta(ADD, "Add folder", "Waiting for the host to save")
    } else {
        components::secondary_button(ADD, "Add folder").on_click(cx.listener(
            move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                add_draft_folder(session_id, cx);
            },
        ))
    }
    .debug_selector(|| ADD.to_owned())
    .flex_none();
    let form = if narrow {
        col()
            .gap(px(8.0))
            .child(name)
            .child(path)
            .child(row().child(add))
    } else {
        row()
            .gap(px(8.0))
            .child(name.flex_none().w(px(180.0)))
            .child(path.flex_1())
            .child(add)
    };
    col()
        .gap(px(8.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(form)
        .children(draft.folder_error.clone().map(|problem| {
            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, problem)
                .debug_selector(|| "project-settings-folder-error".to_owned())
        }))
}

/// "2 of 128".
pub(super) fn count_text(draft: &ProjectSettingsDraft) -> String {
    format!("{} of {MAX_TRACKED_FOLDERS}", draft.tracked_folders.len())
}

pub(super) fn render_folders(
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut rows: Vec<AnyElement> = draft
        .tracked_folders
        .iter()
        .enumerate()
        .map(|(idx, folder)| {
            folder_row(idx, folder, draft.saving, narrow, bump, cx).into_any_element()
        })
        .collect();
    if rows.is_empty() {
        rows.push(
            row()
                .min_h(px(44.0))
                .px(px(16.0))
                .py(px(8.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "No extra folders. New threads work in the project's own folder.",
                ))
                .into_any_element(),
        );
    }
    rows.push(add_row(draft, narrow, bump, cx).into_any_element());
    col()
        .gap(px(10.0))
        .child(
            row()
                .justify_between()
                .child(components::section_label("FOLDERS"))
                .child(
                    components::metadata(theme::size::CHROME_SMALL + bump, count_text(draft))
                        .debug_selector(|| "project-settings-folder-count".to_owned()),
                ),
        )
        .child(rows_card(rows))
}
