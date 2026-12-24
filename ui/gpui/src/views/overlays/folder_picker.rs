//! Multirepo tracked-folder toggle chips and project/folder selection helpers for New Thread.

use std::collections::{BTreeMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, EntityId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;
use akort_ui_settings::project_settings::folders::{
    normalize_folder_path, normalize_tracked_folder_name,
};

use super::{OverlayUiStore, project_display_name};

const FOLDER_PICKER_MAX_H: f32 = 108.0;

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectChoice {
    pub id: String,
    pub label: String,
    pub settings: Option<v1::ProjectSettings>,
    pub revision: u64,
    pub tracked_folders: Vec<v1::TrackedFolder>,
}

pub fn available_projects(session: &DesktopSession) -> Vec<ProjectChoice> {
    let active_project = session
        .active_mission()
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty());

    let mut archived_ids = HashSet::new();
    let mut by_id: BTreeMap<String, ProjectChoice> = BTreeMap::new();

    for project in session.all_projects() {
        let Some(r) = project.r#ref.as_ref().filter(|r| !r.id.trim().is_empty()) else {
            continue;
        };
        let id = r.id.trim().to_owned();
        if project.settings.as_ref().is_some_and(|s| s.archived) {
            archived_ids.insert(id);
            continue;
        }
        let label = if project.name.trim().is_empty() {
            project_display_name(&id)
        } else {
            project.name.trim().to_owned()
        };
        let tracked_folders = project
            .settings
            .as_ref()
            .map(|s| s.tracked_folders.clone())
            .unwrap_or_default();
        by_id.insert(
            id.clone(),
            ProjectChoice {
                id,
                label,
                settings: project.settings.clone(),
                revision: r.revision,
                tracked_folders,
            },
        );
    }

    for mission in session.snapshot.missions.values() {
        let id = mission.project_id.trim();
        if id.is_empty() || archived_ids.contains(id) || by_id.contains_key(id) {
            continue;
        }
        by_id.insert(
            id.to_owned(),
            ProjectChoice {
                id: id.to_owned(),
                label: project_display_name(id),
                settings: None,
                revision: 0,
                tracked_folders: Vec::new(),
            },
        );
    }

    let mut choices = Vec::new();
    if let Some(active) = active_project
        && let Some(choice) = by_id.remove(active)
    {
        choices.push(choice);
    }
    let mut rest: Vec<ProjectChoice> = by_id.into_values().collect();
    rest.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    choices.extend(rest);

    if choices.is_empty() {
        choices.push(ProjectChoice {
            id: "proj-default".to_owned(),
            label: "Workspace".to_owned(),
            settings: None,
            revision: 0,
            tracked_folders: Vec::new(),
        });
    }
    choices
}

pub fn toggle_folder_selection(selected: &mut Vec<String>, folder_path: &str) {
    if let Some(pos) = selected.iter().position(|p| p == folder_path) {
        selected.remove(pos);
    } else {
        selected.push(folder_path.to_owned());
    }
}

pub fn resolve_selected_project<'a>(
    projects: &'a [ProjectChoice],
    selected_project_id: Option<&str>,
) -> Option<&'a ProjectChoice> {
    match selected_project_id {
        Some(pid) => projects.iter().find(|p| p.id == pid),
        None => projects.first(),
    }
}

pub fn next_project_id(projects: &[ProjectChoice], current_id: Option<&str>) -> Option<String> {
    if projects.is_empty() {
        return None;
    }
    let next_idx = current_id
        .and_then(|id| projects.iter().position(|p| p.id == id))
        .map_or(0, |idx| (idx + 1) % projects.len());
    Some(projects[next_idx].id.clone())
}

pub fn validate_submission_selection<'a>(
    projects: &'a [ProjectChoice],
    selected_project_id: Option<&str>,
    selected_folders: &[String],
) -> Result<(&'a ProjectChoice, Vec<String>), String> {
    let Some(project) = resolve_selected_project(projects, selected_project_id) else {
        return Err(
            "Selected project is no longer active (archived or deleted). Choose another project."
                .to_owned(),
        );
    };
    if selected_folders.is_empty() {
        return Ok((project, Vec::new()));
    }
    let allowed: HashSet<String> = project
        .tracked_folders
        .iter()
        .map(|f| normalize_folder_path(&f.path))
        .collect();
    for folder in selected_folders {
        if !allowed.contains(&normalize_folder_path(folder)) {
            return Err(format!(
                "Selected folder is no longer tracked by {}: {}",
                project.label, folder
            ));
        }
    }
    Ok((project, selected_folders.to_vec()))
}

pub fn render_inline_error(err: String, bump: f32) -> AnyElement {
    div()
        .id("new-thread-error")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(16.0))
        .py(px(6.0))
        .bg(theme::STATUS_RED)
        .border_t_1()
        .border_color(theme::DANGER.alpha(0.35))
        .child(components::icon("circle-x", 12.0, theme::DANGER))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::DANGER,
            err,
        ))
        .into_any_element()
}

pub fn render_folder_picker(
    session_id: EntityId,
    tracked_folders: &[v1::TrackedFolder],
    selected_folders: &[String],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let hint = if selected_folders.is_empty() {
        "Default workspace root (click to scope)".to_owned()
    } else if selected_folders.len() == 1 {
        "1 folder selected".to_owned()
    } else {
        format!(
            "{} folders selected · 1st is Primary",
            selected_folders.len()
        )
    };
    let show_primary_badge = selected_folders.len() >= 2;
    let primary_path = selected_folders.first().map(String::as_str);

    let chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .children(tracked_folders.iter().enumerate().map(|(idx, folder)| {
            let path = folder.path.clone();
            let active = selected_folders.iter().any(|p| p == &path);
            let is_primary = show_primary_badge && primary_path == Some(path.as_str());
            let label = normalize_tracked_folder_name(&folder.path, &folder.name);
            let icon_color = if active { theme::ACCENT } else { theme::MUTED };
            let mut chip = div()
                .id(SharedString::from(format!("new-thread-folder-chip-{idx}")))
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded_full()
                .border_1()
                .cursor_pointer()
                .tooltip(components::text_tooltip(path.clone()))
                .child(components::icon("folder-git-2", 12.0, icon_color))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        if active { theme::INK } else { theme::MUTED },
                        label,
                    )
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    }),
                )
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let store = cx.default_global::<OverlayUiStore>();
                    let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                    toggle_folder_selection(&mut st.selected_folders, &path);
                    st.error = None;
                    cx.notify();
                }));
            if is_primary {
                chip = chip.child(
                    div()
                        .id(SharedString::from(format!(
                            "new-thread-folder-primary-{idx}"
                        )))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(theme::PRIMARY.alpha(0.22))
                        .child(
                            components::text(
                                theme::size::TRAY_LABEL + bump,
                                theme::ACCENT,
                                "Primary",
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        ),
                );
            }
            chip = if active {
                chip.bg(theme::TINT)
                    .border_color(theme::PRIMARY)
                    .hover(|s| s.border_color(theme::FOCUS))
            } else {
                chip.bg(theme::PANEL)
                    .border_color(theme::CARD_EDGE)
                    .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
            };
            chip
        }));

    let scroll_chips = div()
        .id("new-thread-folder-chips-scroll")
        .max_h(px(FOLDER_PICKER_MAX_H))
        .overflow_y_scroll()
        .child(chips);

    div()
        .id("new-thread-folder-picker")
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(px(16.0))
        .pb(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::section_label("FOLDERS"))
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::TERTIARY, hint)
                        .truncate(),
                ),
        )
        .child(scroll_chips)
        .into_any_element()
}
