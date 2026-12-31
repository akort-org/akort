//! The project page of Settings: name, icon, folders and archiving, saved as one change.

use gpui::{
    ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, px,
};

use crate::settings::page::{content_width, first_time};
use crate::settings::parts::{SaveState, anchor_target, page_title, save_bar};
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::form::{col, notice, row, rows_card, section, setting_row, title_block};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme;
use akort_ui_session::project_index::project_index;
use akort_ui_session::session::{CaptureSettings, DesktopSession, SettingsAnchor, SettingsPage};

mod draft;
pub mod folders;
pub mod icon_picker;
mod inputs;
pub mod memory;
mod patch;
mod search_facts;

pub(crate) use draft::has_unsaved;
pub use draft::{
    ProjectIconMode, ProjectSettingsDraft, discard_project_draft, draft_for_session, mutate_draft,
    pending_save_attempt_id, save_project_settings,
};
use inputs::{InputSlot, field};
pub use memory::{format_mib_as_gb, memory_state_text, parse_limit_gb};
pub use patch::{ProjectSettingsPatch, build_settings_patch, name_problem, validate_draft};
pub(crate) use search_facts::project_facts;

/// Below this the wide controls go under their label.
const NARROW_W: f32 = 640.0;

/// A row of a card; `stacked` puts the control under the title, where it can use the full width.
fn setting(
    title: &'static str,
    detail: Option<SharedString>,
    control: impl IntoElement,
    stacked: bool,
    bump: f32,
) -> Div {
    if !stacked {
        return setting_row(title, detail, control, bump).min_h(px(52.0));
    }
    col()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(12.0))
        .child(title_block(title, detail, bump).flex_none())
        .child(control)
}

/// Makes a control edit the draft on click; while a save runs it does nothing.
fn editable(
    control: Stateful<Div>,
    saving: bool,
    cx: &mut Context<DesktopSession>,
    edit: impl Fn(&mut ProjectSettingsDraft) + 'static,
) -> Stateful<Div> {
    if saving {
        return control.opacity(0.55).cursor_not_allowed();
    }
    let session_id = cx.entity_id();
    control
        .cursor_pointer()
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            mutate_draft(session_id, cx, |d| {
                edit(d);
                d.error = None;
            });
            inputs::fill(session_id, cx);
            cx.notify();
        }))
}

/// Brings the project's draft up to date with the host and puts it on screen.
fn sync(session: &DesktopSession, project_id: &str, cx: &mut Context<DesktopSession>) {
    inputs::bind(session.entity_id, cx);
    if draft::show(session, project_id, cx) {
        inputs::fill(session.entity_id, cx);
    }
    if let Some(CaptureSettings::ProjectLetters { letters, color }) = session.capture_settings_state
        && first_time(
            session.entity_id,
            session.settings_visit_seq(),
            "project-capture",
            cx,
        )
    {
        mutate_draft(session.entity_id, cx, |d| {
            d.mode = ProjectIconMode::Monogram;
            d.monogram = letters.to_owned();
            d.color = color;
        });
        inputs::fill(session.entity_id, cx);
    }
}

/// Said instead of a form when there is no project to change.
fn render_missing(session: &DesktopSession) -> Div {
    let (title, detail) = if session.snapshot.projects_hydrated || session.projects_loaded {
        (
            "Project not found",
            "It was deleted, or this workspace no longer lists it.".to_owned(),
        )
    } else if let Some(error) = &session.projects_error {
        ("Projects could not be loaded", error.clone())
    } else {
        (
            "Loading project",
            "Waiting for the host to list projects.".to_owned(),
        )
    };
    components::card()
        .debug_selector(|| "project-settings-missing".to_owned())
        .child(components::empty_state("folder", title, detail))
}

fn threads_text(session: &DesktopSession, project_id: &str) -> String {
    let index = project_index(session);
    let count = index
        .active
        .iter()
        .chain(&index.archived)
        .find(|group| group.project.id == project_id)
        .map_or(0, |group| group.thread_count());
    match count {
        0 => "No threads".to_owned(),
        1 => "1 thread".to_owned(),
        n => format!("{n} threads"),
    }
}

pub(crate) fn render_project(
    session: &DesktopSession,
    project_id: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let Some(project) = session.project_by_id(project_id) else {
        return render_missing(session);
    };
    sync(session, project_id, cx);
    let bump = layout.type_bump;
    let narrow = content_width(layout) < NARROW_W;
    let name = session.project_name(project_id);
    let draft = draft_for_session(session.entity_id, cx);
    let at = SettingsAnchor::Section;

    let (tile, favicon_note) = icon_picker::live_icon(session, &project, &name, &draft, cx);
    let subtitle = format!(
        "{}. These settings apply to this project only.",
        threads_text(session, project_id)
    );
    let title = row()
        .gap(px(12.0))
        .child(tile)
        .child(page_title(name.clone(), Some(subtitle.into()), None, bump).flex_1());
    let icon = icon_picker::render_icon(&draft, favicon_note, narrow, bump, cx);
    let folders = folders::render_folders(&draft, narrow, bump, cx);
    let memory = memory::render_memory(session, &draft, narrow, bump, cx);
    let archive = render_archive(&draft, bump, cx);
    let stale = draft.stale_remote_notice.clone().map(|text| {
        notice(Tone::Warn, text, bump).debug_selector(|| "project-settings-stale-notice".to_owned())
    });
    let blocked = shown_name_problem(&draft)
        .map(str::to_owned)
        .or_else(|| memory::shown_memory_problem(&draft));
    let save = save_bar(
        "project-settings",
        SaveState {
            dirty: draft.is_unsaved(),
            saving: draft.saving,
            error: draft.error.clone().map(Into::into),
            blocked: blocked.map(Into::into),
        },
        discard_project_draft,
        save_project_settings,
        bump,
        cx,
    );
    col()
        .debug_selector(|| "project-settings-page".to_owned())
        .gap(px(24.0))
        .child(title)
        .child(render_name(&draft, narrow, bump, cx))
        .child(anchor_target(session, &at("icon"), icon, cx))
        .child(anchor_target(session, &at("folders"), folders, cx))
        .child(anchor_target(session, &at("memory"), memory, cx))
        .child(render_shared(&name, bump, cx))
        .child(anchor_target(session, &at("archive"), archive, cx))
        .children(stale)
        .children(save)
}

/// Why the edited name cannot be saved.
fn shown_name_problem(draft: &ProjectSettingsDraft) -> Option<&'static str> {
    draft
        .name_dirty
        .then(|| name_problem(&draft.name))
        .flatten()
}

fn render_name(
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let problem = shown_name_problem(draft);
    let input = field(InputSlot::Name, problem.is_some(), draft.saving, cx);
    let control = col()
        .gap(px(6.0))
        .child(input)
        .children(problem.map(|problem| {
            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, problem)
                .debug_selector(|| "project-settings-name-error".to_owned())
        }));
    let control = if narrow {
        control.w_full()
    } else {
        control.w(px(320.0))
    };
    rows_card([setting("Name", None, control, narrow, bump).into_any_element()])
}

fn render_shared(name: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let links = [
        (
            "project-settings-open-accounts",
            "Open Accounts",
            SettingsPage::Accounts,
        ),
        (
            "project-settings-open-models",
            "Open Models",
            SettingsPage::Models,
        ),
    ]
    .map(|(id, label, page)| {
        components::ghost_button(id, label)
            .debug_selector(move || id.to_owned())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.open_settings(page.clone(), cx);
            }))
    });
    section(
        "SHARED WITH EVERY PROJECT",
        rows_card([setting(
            "Accounts and models",
            Some(format!("{name} uses your app settings.").into()),
            row().gap(px(8.0)).children(links),
            false,
            bump,
        )
        .into_any_element()]),
    )
}

fn render_archive(
    draft: &ProjectSettingsDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    const TOGGLE: &str = "project-settings-archive-toggle";
    let title = if draft.stored_archived() {
        "This project is archived"
    } else {
        "Archive project"
    };
    let (detail, label) = match (draft.archived_dirty, draft.archived) {
        (true, true) => ("It is archived when you save your changes.", "Undo"),
        (true, false) => ("It is unarchived when you save your changes.", "Undo"),
        (false, true) => ("Threads and files on disk are kept.", "Unarchive"),
        (false, false) => ("Threads and files on disk are kept.", "Archive"),
    };
    let toggle = components::secondary_button(TOGGLE, label).debug_selector(|| TOGGLE.to_owned());
    let toggle = editable(toggle, draft.saving, cx, |d| d.archived = !d.archived);
    rows_card([setting(title, Some(detail.into()), toggle, false, bump).into_any_element()])
}
