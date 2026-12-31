//! Where the agents of a new thread work, as the New Thread form offers it.

use gpui::{
    AnyElement, App, ClickEvent, Context, EntityId, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::{available_worktrees, chip_button, submit_prompt};
use crate::views::overlays::OverlayUiStore;
use akort_ui_kit::{components, theme};
use akort_ui_session::session::DesktopSession;
use akort_ui_session::worktree_offer::{self, Launch, Place, WorktreeForm};

const USE_FOLDER: &str = "new-thread-use-project-folder";

pub(super) fn worktree_form(session: EntityId, cx: &mut App) -> &mut WorktreeForm {
    let store = cx.default_global::<OverlayUiStore>();
    let state = store.sessions.entry(session).or_default();
    &mut state.new_thread.worktree
}

/// The folder check of a launch has ended.
fn resume(session: &mut DesktopSession, prompt: String, cx: &mut Context<DesktopSession>) {
    // Closing the form drops the waiting launch, and so does opening it again.
    if session.new_thread_popover_open {
        submit_prompt(session, prompt, true, cx);
    }
}

pub(super) fn follow(
    session: &DesktopSession,
    project_id: Option<&str>,
    folders: &[String],
    cx: &mut Context<DesktopSession>,
) {
    let place = Place::of(session, project_id, folders);
    worktree_offer::follow(place, worktree_form, resume, cx);
}

pub(super) fn launch(
    session: &DesktopSession,
    project_id: &str,
    folders: &[String],
    prompt: &str,
    resumed: bool,
    cx: &mut Context<DesktopSession>,
) -> Launch {
    let place = Place::of(session, Some(project_id), folders);
    worktree_offer::launch(place, prompt, resumed, worktree_form, resume, cx)
}

pub(super) fn render_worktree_chip(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> impl IntoElement + use<> {
    let session_id = cx.entity_id();
    let form = worktree_form(session_id, cx);
    let policy = form.policy();
    let tooltip = form.reason().unwrap_or("Click to switch where agents work");
    let label = available_worktrees(session)
        .into_iter()
        .find(|choice| choice.policy == policy)
        .map(|choice| choice.label)
        .unwrap_or_default();
    chip_button("new-thread-worktree-chip", "git-branch", label, bump)
        .debug_selector(|| "new-thread-worktree-chip".to_owned())
        .tooltip(components::text_tooltip(tooltip))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            worktree_form(session_id, cx).toggle();
            clear_error(session_id, cx);
            cx.notify();
        }))
}

/// Why the form chose the project folder, and the way out where separate copies were asked for.
pub(super) fn render_worktree_note(
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let session_id = cx.entity_id();
    let form = worktree_form(session_id, cx);
    let needs_folder = form.needs_project_folder();
    let note = if form.is_waiting() {
        Some("Checking the project folder. The thread starts right after.")
    } else {
        form.reason()
    };
    if note.is_none() && !needs_folder {
        return None;
    }
    let button = needs_folder.then(|| {
        components::secondary_button(USE_FOLDER, "Use the project folder")
            .debug_selector(|| USE_FOLDER.to_owned())
            .flex_none()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                worktree_form(session_id, cx).use_project_folder();
                clear_error(session_id, cx);
                cx.notify();
            }))
    });
    let note = note.unwrap_or("The host refused separate copies for this project");
    Some(
        div()
            .id("new-thread-worktree-note")
            .debug_selector(|| "new-thread-worktree-note".to_owned())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .pb(px(12.0))
            .child(
                components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, note)
                    .flex_1()
                    .min_w_0(),
            )
            .children(button)
            .into_any_element(),
    )
}

fn clear_error(session: EntityId, cx: &mut App) {
    let store = cx.default_global::<OverlayUiStore>();
    let state = store.sessions.entry(session).or_default();
    state.new_thread.error = None;
}
