//! Quick launch: start a thread in a project without leaving Home.

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::project_icon::render_project_icon;
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, radius};
use crate::v1;
use crate::views::overlays::{
    available_environments, available_projects, available_starting_routes, available_worktrees,
    next_project_id, resolve_selected_project, should_clear_new_thread_prompt,
    validate_submission_selection,
};
use crate::views::sidebar::{ProjectGroup, resolve_project_favicon};

use super::{col, content_width, row, state};

const INPUT_KEY: &str = "home-composer";
const STACKED_BELOW: f32 = 680.0;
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

fn submit(session: &mut DesktopSession, filter: Option<&str>, cx: &mut Context<DesktopSession>) {
    if composer_input(cx).read(cx).text().trim().is_empty() {
        set_error(EMPTY_PROMPT, cx);
        return;
    }
    launch(session, filter, cx);
}

/// Creates the thread through the shared session path; the draft goes only once it is accepted.
fn launch(session: &mut DesktopSession, filter: Option<&str>, cx: &mut Context<DesktopSession>) {
    if session.new_thread_submitting {
        return;
    }
    let st = state(cx);
    let selected = st
        .composer_project
        .clone()
        .or_else(|| filter.map(str::to_owned));
    let policy = if st.shared_checkout {
        v1::WorktreePolicy::SharedCheckout
    } else {
        v1::WorktreePolicy::IsolatedPerLane
    };
    let projects = available_projects(session);
    let project_id = match validate_submission_selection(&projects, selected.as_deref(), &[]) {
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
        env.id,
        draft,
        route,
        Vec::new(),
        cx,
        move |accepted, cx| {
            if !accepted {
                report_failure(cx);
                return false;
            }
            if should_clear_new_thread_prompt(input.read(cx).text(), &submitted) {
                input.update(cx, |i, cx| i.sync_external("", cx));
            }
            true
        },
    );
}

/// The session records the reason right after its callback returns, so read it once it settles.
fn report_failure(cx: &mut Context<DesktopSession>) {
    let session = cx.weak_entity();
    cx.defer(move |cx| {
        let _ = session.update(cx, |session, cx| {
            if let Some(message) = session.last_error.clone() {
                set_error(message, cx);
            }
        });
    });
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
    let sub = cx.subscribe(input, |session, _, event: &TextInputEvent, cx| {
        let filter = state(cx).project_filter.clone();
        match event {
            TextInputEvent::Change(_) => {
                state(cx).error = None;
                cx.notify();
            }
            TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                submit(session, filter.as_deref(), cx);
            }
            TextInputEvent::TertiarySubmit
            | TextInputEvent::Up
            | TextInputEvent::Down
            | TextInputEvent::Tab(_) => {}
        }
    });
    state(cx).input_sub = Some((input_id, sub));
}

/// Focuses the composer on the first frame Home is on screen, unless an overlay owns the keyboard.
fn focus_on_arrival(handle: FocusHandle, blocked: bool) -> gpui::Canvas<()> {
    gpui::canvas(
        move |_, window, cx| {
            let arrived = window.use_keyed_state("home-composer-arrived", cx, |_, _| false);
            if !*arrived.read(cx) {
                arrived.update(cx, |seen, _| *seen = true);
                if !blocked {
                    window.focus(&handle, cx);
                }
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size(px(0.0))
}

pub(super) fn render_composer(
    session: &DesktopSession,
    groups: &[ProjectGroup],
    filter: Option<&str>,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let input = composer_input(cx);
    ensure_subscription(&input, cx);
    let focus = input.focus_handle(cx);
    let error = state(cx).error.clone();
    let stacked = content_width(layout) < STACKED_BELOW;

    let click_focus = focus.clone();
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
    let chip = render_project_chip(session, groups, filter, bump, cx);
    let toggle = render_worktree_toggle(session, bump, cx);
    let start = render_start(session, cx);

    let body = if stacked {
        col().gap(px(8.0)).child(field.px(px(4.0))).child(
            row()
                .gap(px(8.0))
                .child(chip)
                .child(toggle)
                .child(div().flex_1())
                .child(start),
        )
    } else {
        row()
            .items_end()
            .gap(px(12.0))
            .child(chip)
            .child(field)
            .child(toggle)
            .child(start)
    };
    let mut card = components::card()
        .relative()
        .p(px(12.0))
        .gap(px(8.0))
        .child(focus_on_arrival(focus, session.main_window_overlay_open()))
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
    groups: &[ProjectGroup],
    filter: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let projects = available_projects(session);
    let selected = state(cx)
        .composer_project
        .clone()
        .or_else(|| filter.map(str::to_owned));
    let project = resolve_selected_project(&projects, selected.as_deref());
    let current = project.map(|p| p.id.as_str()).or(selected.as_deref());
    let next = next_project_id(&projects, current);
    let (label, tile) = match project {
        Some(project) => {
            let favicon = groups
                .iter()
                .find(|g| g.id == project.id)
                .and_then(|group| resolve_project_favicon(group, session, cx));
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
    if projects.len() > 1 || project.is_none() {
        chip = chip
            .hover(|s| s.bg(theme::SURFACE_ACTIVE).border_color(theme::HOVER_EDGE))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Switch project"))
            .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                let st = state(cx);
                st.composer_project = next.clone();
                st.error = None;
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
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::size::MONO_COUNTER))
                .px(px(4.0))
                .rounded(px(radius::CHIP))
                .bg(theme::ON_PRIMARY.alpha(0.18))
                .child("↵"),
        )
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let filter = state(cx).project_filter.clone();
            submit(s, filter.as_deref(), cx);
        }))
        .into_any_element()
}
