//! The project page of Settings: icon and favicon, tracked folders, and archiving.

use gpui::{
    ClickEvent, Context, Div, EntityId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components::{self, Tone};
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, SettingsAnchor};
use crate::theme;
use crate::views::settings::parts::{SaveState, anchor_target, page_title, save_bar};
use crate::views::settings::widgets::notice;

mod draft;
pub mod folders;
pub mod icon_picker;
mod inputs;

pub(in crate::views) use draft::has_unsaved;
pub use draft::{
    ProjectIconMode, ProjectSettingsDraft, ProjectSettingsPatch, build_settings_patch,
    discard_project_draft, draft_for_session, mutate_draft, pending_save_attempt_id,
    save_project_settings, validate_draft,
};
use inputs::{InputSlot, page_input};

pub(crate) fn hrow() -> Div {
    div().flex().flex_row().items_center()
}

pub(crate) fn vcol() -> Div {
    div().flex().flex_col()
}

/// Brings the project's draft up to date with the host and puts it on screen.
fn sync(session: &DesktopSession, project_id: &str, cx: &mut Context<DesktopSession>) {
    inputs::bind(session.entity_id, cx);
    if draft::show(session, project_id, cx) {
        inputs::fill(session.entity_id, cx);
    }
}

pub(in crate::views) fn render_project(
    session: &DesktopSession,
    project_id: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    if session.projects_hydrated && session.project_by_id(project_id).is_none() {
        return components::card().child(components::empty_state(
            "folder",
            "Project not found",
            "This workspace no longer lists it.",
        ));
    }
    sync(session, project_id, cx);
    let sid = session.entity_id;
    let name = session.project_name(project_id);
    let draft = draft_for_session(sid, cx);
    let at = SettingsAnchor::Section;
    let icon =
        icon_picker::render_icon_picker_section(session, project_id, &name, &draft, bump, cx);
    let folders = folders::render_tracked_folders_section(&draft, bump, cx);
    let archive = render_archive_row(sid, draft.archived, draft.saving, bump, cx);
    let stale = draft.stale_remote_notice.clone().map(|text| {
        notice(Tone::Warn, text, bump).debug_selector(|| "project-settings-stale-notice".to_owned())
    });
    let save = save_bar(
        "project-settings",
        SaveState {
            dirty: draft.is_unsaved(),
            saving: draft.saving,
            error: draft.error.clone().map(Into::into),
        },
        discard_project_draft,
        save_project_settings,
        bump,
        cx,
    );
    vcol()
        .debug_selector(|| "project-settings-page".to_owned())
        .gap(px(24.0))
        .child(page_title(
            name,
            Some("These settings apply to this project only.".into()),
            None,
            bump,
        ))
        .child(anchor_target(session, &at("icon"), icon, cx))
        .child(anchor_target(session, &at("folders"), folders, cx))
        .child(anchor_target(session, &at("archive"), archive, cx))
        .children(stale)
        .children(save)
}

fn render_archive_row(
    sid: EntityId,
    archived: bool,
    saving: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (title, btn_label) = if archived {
        ("Project is archived", "Unarchive Project")
    } else {
        ("Archive project", "Archive Project")
    };
    let toggle = if saving {
        components::disabled_cta(
            "project-settings-archive-toggle",
            btn_label,
            "Saving project settings…",
        )
        .flex_none()
        .opacity(0.55)
        .into_any_element()
    } else {
        components::secondary_button("project-settings-archive-toggle", btn_label)
            .flex_none()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                mutate_draft(sid, cx, |d| {
                    d.archived = !d.archived;
                    d.error = None;
                });
                cx.notify();
            }))
            .into_any_element()
    };
    hrow()
        .justify_between()
        .gap(px(12.0))
        .p(px(12.0))
        .rounded(px(theme::radius::INPUT))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            vcol()
                .gap(px(3.0))
                .min_w_0()
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, title)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Threads and files on disk are kept",
                )),
        )
        .child(toggle)
}
