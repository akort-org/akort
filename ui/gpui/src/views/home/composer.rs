//! Quick launch: start a thread in a project without leaving Home.

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use crate::views::overlays::{
    ProjectChoice, ThreadMode, available_environments, available_projects,
    available_starting_routes, available_worktrees, next_project_id, resolve_selected_project,
    should_clear_new_thread_prompt, validate_submission_selection,
};
use crate::views::sidebar::resolve_project_favicon;
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::project_index::ProjectIndex;
use akort_ui_session::session::{DesktopSession, ThreadLaunch};

use super::{PAGE_W, col, content_width, row, select_project, state};

const INPUT_KEY: &str = "home-composer";
/// Below the full page width the text field would get less than 200 px beside the controls.
const STACKED_BELOW: f32 = PAGE_W;
const EMPTY_PROMPT: &str = "Describe what you want to work on first.";

pub fn composer_input(cx: &mut App) -> Entity<TextInput> {
    input_for(
        INPUT_KEY,
        TextInputConfig::composer("What do you want to work on?"),
        cx,
    )
}

pub fn composer_error(cx: &mut Context<DesktopSession>) -> Option<String> {
    state(cx).error.clone()
}

fn set_error(message: impl Into<String>, cx: &mut Context<DesktopSession>) {
    state(cx).error = Some(message.into());
    cx.notify();
}

/// The project a launch goes to: the chip shows it and the submission uses it.
struct Target {
    projects: Vec<ProjectChoice>,
    selected: Option<String>,
}

impl Target {
    /// The page's filter comes first. A selection that vanished stays selected, so nothing else takes its place unasked.
    fn resolve(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Self {
        let st = state(cx);
        let filter = &session.center.project;
        Self {
            selected: [filter, &st.composer_project, &st.draft_project]
                .into_iter()
                .find_map(Clone::clone),
            projects: available_projects(session),
        }
    }

    fn project(&self) -> Option<&ProjectChoice> {
        resolve_selected_project(&self.projects, self.selected.as_deref())
    }

    fn id(&self) -> Option<&str> {
        self.project()
            .map(|p| p.id.as_str())
            .or(self.selected.as_deref())
    }
}

/// The project a launch from Home goes to; `None` when the user has to choose one.
pub fn composer_project_id(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<String> {
    Target::resolve(session, cx).project().map(|p| p.id.clone())
}

fn submit(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    if composer_input(cx).read(cx).text().trim().is_empty() {
        set_error(EMPTY_PROMPT, cx);
        return;
    }
    launch(session, cx);
}

/// Creates the thread through the shared session path; the draft goes only once it is accepted.
fn launch(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    if session.new_thread_submitting {
        return;
    }
    let policy = if state(cx).shared_checkout {
        v1::WorktreePolicy::SharedCheckout
    } else {
        v1::WorktreePolicy::IsolatedPerLane
    };
    let mode = state(cx).thread_mode;
    let target = Target::resolve(session, cx);
    let project_id =
        match validate_submission_selection(&target.projects, target.selected.as_deref(), &[]) {
            Ok((project, _)) => project.id.clone(),
            Err(message) => return set_error(message, cx),
        };
    let Some(env) = available_environments(session).into_iter().next() else {
        return set_error("This computer is not connected yet.", cx);
    };
    let route = available_starting_routes(session, &env.id)
        .into_iter()
        .next()
        .and_then(|choice| choice.route);
    state(cx).error = None;

    let input = composer_input(cx);
    let draft = input.read(cx).text().to_owned();
    let submitted = draft.clone();
    session.create_thread_with_folders_and_callback(
        project_id,
        policy,
        mode.into(),
        env.id,
        draft,
        route,
        Vec::new(),
        cx,
        move |launch, cx| {
            match launch {
                ThreadLaunch::Accepted => {}
                ThreadLaunch::Detached => return false,
                ThreadLaunch::Failed { reason, .. } => {
                    set_error(reason, cx);
                    return false;
                }
            }
            // The mode was for this thread only; one picked since then is for the next.
            let st = state(cx);
            if st.thread_mode == mode {
                st.thread_mode = ThreadMode::default();
            }
            if should_clear_new_thread_prompt(input.read(cx).text(), &submitted) {
                input.update(cx, |i, cx| i.sync_external("", cx));
                state(cx).draft_project = None;
            }
            true
        },
    );
}

fn ensure_subscription(input: &Entity<TextInput>, cx: &mut Context<DesktopSession>) {
    let input_id = input.entity_id();
    if state(cx)
        .input_sub
        .as_ref()
        .is_some_and(|(id, _)| *id == input_id)
    {
        return;
    }
    let sub = cx.subscribe(
        input,
        |session, _, event: &TextInputEvent, cx| match event {
            TextInputEvent::Change(text) => {
                let target = Target::resolve(session, cx);
                let st = state(cx);
                st.error = None;
                st.draft_project = target
                    .id()
                    .filter(|_| !text.trim().is_empty())
                    .map(str::to_owned);
                cx.notify();
            }
            TextInputEvent::Submit | TextInputEvent::SecondarySubmit
                if session.home_owns_input() =>
            {
                submit(session, cx);
            }
            TextInputEvent::Submit
            | TextInputEvent::SecondarySubmit
            | TextInputEvent::TertiarySubmit
            | TextInputEvent::Up
            | TextInputEvent::Down
            | TextInputEvent::Tab(_) => {}
        },
    );
    state(cx).input_sub = Some((input_id, sub));
}

/// Focuses the composer once Home is on screen and no overlay owns the keyboard.
/// Belongs to the page: inside the composer's row it would take the focus again on every scroll back.
pub(super) fn focus_on_arrival(handle: FocusHandle, blocked: bool) -> gpui::Canvas<()> {
    gpui::canvas(
        move |_, window, cx| {
            let arrived = window.use_keyed_state("home-composer-arrived", cx, |_, _| false);
            if !blocked && !*arrived.read(cx) {
                arrived.update(cx, |seen, _| *seen = true);
                window.focus(&handle, cx);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size(px(0.0))
}

pub(super) fn render_composer(
    session: &DesktopSession,
    index: &ProjectIndex,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let input = composer_input(cx);
    ensure_subscription(&input, cx);
    let click_focus = input.focus_handle(cx);
    let error = state(cx).error.clone();
    let stacked = content_width(layout) < STACKED_BELOW;

    let field = div()
        .id("home-composer-field")
        .debug_selector(|| "home-composer-field".to_owned())
        .flex_1()
        .min_w_0()
        .py(px(6.0))
        .cursor_text()
        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
            window.focus(&click_focus, cx);
        }))
        .child(input);
    let chip = render_project_chip(session, index, bump, cx);
    let toggle = render_worktree_toggle(session, bump, cx);
    let mode = render_mode_toggle(bump, cx);
    let start = render_start(session, cx);

    let body = if stacked {
        col().gap(px(8.0)).child(field.px(px(4.0))).child(
            row()
                .items_end()
                .gap(px(8.0))
                .child(
                    row()
                        .flex_1()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(chip)
                        .child(toggle)
                        .child(mode),
                )
                .child(start),
        )
    } else {
        row()
            .items_end()
            .gap(px(12.0))
            .child(chip)
            .child(field)
            .child(toggle)
            .child(mode)
            .child(start)
    };
    let mut card = components::card()
        .relative()
        .p(px(12.0))
        .gap(px(8.0))
        .child(body);
    if let Some(message) = error {
        card = card.child(
            row()
                .id("home-composer-error")
                .debug_selector(|| "home-composer-error".to_owned())
                .gap(px(6.0))
                .child(components::icon("info", 13.0, theme::DANGER))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, message)
                        .flex_1()
                        .min_w_0(),
                ),
        );
    }
    card.into_any_element()
}

fn render_project_chip(
    session: &DesktopSession,
    index: &ProjectIndex,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let target = Target::resolve(session, cx);
    let project = target.project();
    let next = next_project_id(&target.projects, target.id());
    let (label, tile) = match project {
        Some(project) => {
            let favicon = index
                .active
                .iter()
                .find(|threads| threads.project.id == project.id)
                .and_then(|threads| resolve_project_favicon(&threads.project, session, cx));
            (
                project.label.clone(),
                render_project_icon(&project.label, project.settings.as_ref(), favicon, 18.0)
                    .into_any_element(),
            )
        }
        None => (
            "Choose a project".to_owned(),
            components::icon("folder", 14.0, theme::MUTED).into_any_element(),
        ),
    };
    let mut chip = control("home-composer-project")
        .rounded(px(radius::BTN))
        .max_w(px(220.0))
        .child(tile)
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, label)
                .font_weight(FontWeight::MEDIUM)
                .min_w_0()
                .truncate(),
        );
    if target.projects.len() > 1 || project.is_none() {
        chip = chip
            .hover(|s| s.bg(theme::SURFACE_ACTIVE).border_color(theme::HOVER_EDGE))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Switch project"))
            .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                if session.center.project.is_some() {
                    select_project(session, next.clone(), cx);
                } else {
                    state(cx).composer_project = next.clone();
                }
                state(cx).error = None;
                cx.notify();
            }));
    }
    chip.into_any_element()
}

fn control(id: &'static str) -> gpui::Stateful<gpui::Div> {
    row()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex_none()
        .gap(px(6.0))
        .h(px(32.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
}

fn render_worktree_toggle(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let isolated = !state(cx).shared_checkout;
    let policy = if isolated {
        v1::WorktreePolicy::IsolatedPerLane
    } else {
        v1::WorktreePolicy::SharedCheckout
    };
    let label = available_worktrees(session)
        .into_iter()
        .find(|choice| choice.policy == policy)
        .map(|choice| choice.label)
        .unwrap_or_default();
    let (icon_color, text_color) = if isolated {
        (theme::ACCENT, theme::BODY)
    } else {
        (theme::TERTIARY, theme::MUTED)
    };
    control("home-composer-worktree")
        .rounded_full()
        .hover(|s| s.bg(theme::SURFACE_ACTIVE).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .tooltip(components::text_tooltip(if isolated {
            "Works on a separate copy. Click to use your current branch."
        } else {
            "Works on your current branch. Click to use a separate copy."
        }))
        .child(components::icon("git-branch", 13.0, icon_color))
        .child(components::text(
            theme::size::CHROME + bump,
            text_color,
            label,
        ))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let st = state(cx);
            st.shared_checkout = !st.shared_checkout;
            cx.notify();
        }))
        .into_any_element()
}

fn render_mode_toggle(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let mode = state(cx).thread_mode;
    let (icon_color, text_color) = match mode {
        ThreadMode::WorkflowFirst => (theme::ACCENT, theme::BODY),
        ThreadMode::Direct => (theme::TERTIARY, theme::MUTED),
    };
    control("home-composer-mode")
        .debug_selector(move || mode.selector("home-composer-mode"))
        .rounded_full()
        .hover(|s| s.bg(theme::SURFACE_ACTIVE).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .tooltip(components::text_tooltip(mode.tooltip()))
        .child(components::icon(mode.icon(), 13.0, icon_color))
        .child(components::text(
            theme::size::CHROME + bump,
            text_color,
            mode.label(),
        ))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let st = state(cx);
            st.thread_mode = st.thread_mode.toggled();
            cx.notify();
        }))
        .into_any_element()
}

fn render_start(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> AnyElement {
    if session.new_thread_submitting {
        return components::disabled_cta("home-start-pending", "Creating…", "Creating thread…")
            .flex_none()
            .h(px(32.0))
            .into_any_element();
    }
    components::primary_button("home-start-thread", "Start thread")
        .debug_selector(|| "home-start-thread".to_owned())
        .flex_none()
        .h(px(32.0))
        .gap(px(8.0))
        .child(components::primary_keycap("↵"))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            submit(s, cx);
        }))
        .into_any_element()
}
