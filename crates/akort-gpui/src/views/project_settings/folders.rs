//! Multirepo tracked folders manager section for the Project Settings modal.

use gpui::{
    AnyElement, ClickEvent, Context, EntityId, Focusable as _, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::DesktopSession;
use crate::theme;
use crate::v1;

use super::{InputSlot, ProjectSettingsDraft, draft_for_session, modal_input, mutate_draft};

pub fn normalize_folder_path(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        if trimmed.starts_with('/') {
            return "/".to_owned();
        }
        return trimmed.to_owned();
    }
    let bytes = stripped.as_bytes();
    if bytes.len() == 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && let Some(&sep) = trimmed.as_bytes().get(2)
    {
        return format!("{stripped}{}", sep as char);
    }
    stripped.to_owned()
}

pub fn normalize_tracked_folder_name(path: &str, name: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let normalized = normalize_folder_path(path);
    if normalized.ends_with(['/', '\\']) {
        return normalized;
    }
    normalized
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(normalized.as_str())
        .to_owned()
}

/// Validates and constructs a tracked folder via `akort_client::Command::update_project` (which calls `akort_proto::validate_tracked_folders`).
pub fn validate_candidate_folder(
    existing: &[v1::TrackedFolder],
    raw_name: &str,
    raw_path: &str,
) -> Result<v1::TrackedFolder, String> {
    let path_trimmed = raw_path.trim();
    let raw_candidate = v1::TrackedFolder {
        path: path_trimmed.to_owned(),
        name: normalize_tracked_folder_name(path_trimmed, raw_name),
    };
    let mut check_list = existing.to_vec();
    check_list.push(raw_candidate);
    akort_client::Command::update_project(None, None, None, false, None, None, true, check_list)
        .map_err(|err| err.to_string())?;

    let normalized_path = normalize_folder_path(path_trimmed);
    Ok(v1::TrackedFolder {
        name: normalize_tracked_folder_name(&normalized_path, raw_name),
        path: normalized_path,
    })
}

pub(crate) fn add_draft_folder(session_id: EntityId, cx: &mut Context<DesktopSession>) {
    let draft = draft_for_session(session_id, cx);
    if draft.saving {
        return;
    }
    match validate_candidate_folder(
        &draft.tracked_folders,
        &draft.new_folder_name,
        &draft.new_folder_path,
    ) {
        Ok(folder) => {
            mutate_draft(session_id, cx, |d| {
                d.tracked_folders.push(folder);
                d.new_folder_name.clear();
                d.new_folder_path.clear();
                d.error = None;
            });
            let name_in = modal_input(InputSlot::FolderName, cx);
            let path_in = modal_input(InputSlot::FolderPath, cx);
            name_in.update(cx, |i, cx| i.sync_external("", cx));
            path_in.update(cx, |i, cx| i.sync_external("", cx));
            cx.notify();
        }
        Err(msg) => {
            mutate_draft(session_id, cx, |d| d.error = Some(msg));
            cx.notify();
        }
    }
}

pub fn render_tracked_folders_section(
    draft: &ProjectSettingsDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let session_id = cx.entity_id();
    let disabled = draft.saving;
    let name_in = modal_input(InputSlot::FolderName, cx);
    let path_in = modal_input(InputSlot::FolderPath, cx);
    let name_focus = name_in.focus_handle(cx);
    let path_focus = path_in.focus_handle(cx);

    let mut list = div().flex().flex_col().gap(px(6.0));
    if draft.tracked_folders.is_empty() {
        list = list.child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(theme::radius::BTN))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::HAIRLINE)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "No extra tracked folders. New threads default to the project workspace root.",
                )),
        );
    } else {
        for (idx, folder) in draft.tracked_folders.iter().enumerate() {
            let display_name = normalize_tracked_folder_name(&folder.path, &folder.name);
            list = list.child(
                div()
                    .id(SharedString::from(format!(
                        "project-settings-folder-row-{idx}"
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(theme::radius::BTN))
                    .bg(theme::RAISED)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_1()
                            .min_w_0()
                            .child(components::icon("folder-git-2", 13.0, theme::ACCENT))
                            .child(
                                components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    theme::INK,
                                    display_name,
                                )
                                .font_weight(FontWeight::MEDIUM)
                                .flex_none(),
                            )
                            .child(
                                components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    folder.path.clone(),
                                )
                                .min_w_0()
                                .truncate(),
                            ),
                    )
                    .child({
                        let remove_btn = div()
                            .id(SharedString::from(format!(
                                "project-settings-folder-remove-{idx}"
                            )))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(theme::radius::CHIP))
                            .tooltip(components::text_tooltip("Remove folder"))
                            .child(components::icon("x", 12.0, theme::MUTED));
                        if disabled {
                            remove_btn.opacity(0.45).cursor_not_allowed()
                        } else {
                            remove_btn
                                .hover(|s| s.bg(theme::STATUS_RED))
                                .cursor_pointer()
                                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    mutate_draft(session_id, cx, |d| {
                                        if idx < d.tracked_folders.len() {
                                            d.tracked_folders.remove(idx);
                                            d.error = None;
                                        }
                                    });
                                    cx.notify();
                                }))
                        }
                    }),
            );
        }
    }

    let name_box = {
        let base = div()
            .id("project-settings-folder-name-input")
            .w(px(160.0))
            .flex_none()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(theme::radius::BTN))
            .bg(theme::NAV)
            .border_1()
            .border_color(theme::INPUT_EDGE)
            .child(name_in);
        if disabled {
            base.opacity(0.55).cursor_not_allowed()
        } else {
            base.cursor_text()
                .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    window.focus(&name_focus, cx);
                }))
        }
    };
    let path_box = {
        let base = div()
            .id("project-settings-folder-path-input")
            .flex_1()
            .min_w_0()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(theme::radius::BTN))
            .bg(theme::NAV)
            .border_1()
            .border_color(theme::INPUT_EDGE)
            .child(path_in);
        if disabled {
            base.opacity(0.55).cursor_not_allowed()
        } else {
            base.cursor_text()
                .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    window.focus(&path_focus, cx);
                }))
        }
    };
    let add_btn = if disabled {
        components::disabled_cta(
            "project-settings-folder-add",
            "Add Folder",
            "Saving project settings…",
        )
        .flex_none()
        .opacity(0.55)
        .into_any_element()
    } else {
        components::secondary_button("project-settings-folder-add", "Add Folder")
            .flex_none()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                add_draft_folder(session_id, cx);
            }))
            .into_any_element()
    };
    let add_form = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(name_box)
        .child(path_box)
        .child(add_btn);

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("FOLDERS"))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("{}/128", draft.tracked_folders.len()),
                )),
        )
        .child(list)
        .child(add_form)
        .into_any_element()
}
