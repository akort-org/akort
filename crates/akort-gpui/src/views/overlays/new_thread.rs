use std::collections::BTreeSet;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClickEvent, Context, Entity, EntityId,
    Focusable as _, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::perf::ease_out_quint;
use crate::session::{DesktopSession, resolve_agent_route_view};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;
use crate::v1;
use crate::views::shortcuts::shift_chord;

use super::{
    AutoFocusSlot, OverlayUiStore, auto_focus_hook, overlay_keycap, project_display_name,
    top_highlight_seam,
};

pub(super) const NEW_THREAD_W: f32 = 480.0;
pub(super) const NEW_THREAD_INPUT_KEY: &str = "new-thread-prompt";

#[derive(Default)]
pub(super) struct NewThreadState {
    pub(super) was_open: bool,
    pub(super) last_open_seq: u64,
    pub(super) pending_focus: bool,
    pub(super) project_index: usize,
    pub(super) worktree_index: usize,
    pub(super) env_index: usize,
    pub(super) route_index: usize,
    pub(super) open_gen: u64,
    pub(super) sub: Option<(EntityId, Subscription)>,
}

pub(super) fn should_clear_new_thread_prompt(current_prompt: &str, submitted_prompt: &str) -> bool {
    current_prompt == submitted_prompt
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProjectChoice {
    pub(super) id: String,
    pub(super) label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorktreeChoice {
    pub(super) label: String,
    pub(super) policy: v1::WorktreePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EnvChoice {
    pub(super) id: String,
    pub(super) label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct StartingRouteChoice {
    pub(super) label: String,
    pub(super) route: Option<v1::RouteTarget>,
}

pub(super) fn available_projects(session: &DesktopSession) -> Vec<ProjectChoice> {
    let active_project = session
        .active_mission()
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty());

    let mut ids: BTreeSet<String> = session
        .snapshot
        .missions
        .values()
        .map(|m| m.project_id.clone())
        .filter(|id| !id.is_empty())
        .collect();

    ids.extend(session.snapshot.projects.keys().cloned());
    let label_for = |id: &str| {
        session
            .snapshot
            .projects
            .get(id)
            .filter(|project| !project.name.trim().is_empty())
            .map_or_else(|| project_display_name(id), |project| project.name.clone())
    };
    let mut choices = Vec::new();
    if let Some(active) = active_project
        && ids.remove(active)
    {
        choices.push(ProjectChoice {
            id: active.to_owned(),
            label: label_for(active),
        });
    }
    let mut rest: Vec<ProjectChoice> = ids
        .into_iter()
        .map(|id| ProjectChoice {
            label: label_for(&id),
            id,
        })
        .collect();
    rest.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    choices.extend(rest);

    if choices.is_empty() {
        choices.push(ProjectChoice {
            id: "proj-default".to_owned(),
            label: "Workspace".to_owned(),
        });
    }
    choices
}

pub(super) fn available_worktrees(_session: &DesktopSession) -> Vec<WorktreeChoice> {
    vec![
        WorktreeChoice {
            label: "New worktree".to_owned(),
            policy: v1::WorktreePolicy::IsolatedPerLane,
        },
        WorktreeChoice {
            label: "Current branch".to_owned(),
            policy: v1::WorktreePolicy::SharedCheckout,
        },
    ]
}

pub(super) fn available_environments(session: &DesktopSession) -> Vec<EnvChoice> {
    vec![EnvChoice {
        id: session.snapshot.environment_id.clone(),
        label: "Local".to_owned(),
    }]
}

fn has_active_healthy_account(session: &DesktopSession, harness_key: &str) -> bool {
    session.snapshot.accounts.values().any(|acc| {
        acc.harness_key == harness_key
            && acc.status == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
            && acc.health == Some(v1::AccountHealth::Healthy as i32)
    })
}

fn pool_for_harness<'a>(session: &'a DesktopSession, harness_key: &str) -> Option<&'a str> {
    session
        .snapshot
        .pools
        .values()
        .find(|p| p.harness_key == harness_key)
        .map(|p| p.pool_key.as_str())
        .filter(|k| !k.is_empty())
}

pub(super) fn available_starting_routes(
    session: &DesktopSession,
    selected_env_id: &str,
) -> Vec<StartingRouteChoice> {
    let coord_route = session
        .coordinator_agent_id()
        .map(|id| resolve_agent_route_view(&session.snapshot, &id))
        .filter(|view| !view.harness_key.is_empty() && !view.model_key.is_empty());

    let mut connected_models: Vec<&v1::Model> = session
        .snapshot
        .models
        .values()
        .filter(|model| {
            session
                .snapshot
                .harnesses
                .get(&model.harness_key)
                .is_some_and(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
                && pool_for_harness(session, &model.harness_key).is_some()
                && has_active_healthy_account(session, &model.harness_key)
        })
        .collect();
    connected_models.sort_by(|a, b| {
        a.harness_key
            .cmp(&b.harness_key)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.model_key.cmp(&b.model_key))
    });

    let build_target = |model: &v1::Model| -> Option<v1::RouteTarget> {
        let pool_key = pool_for_harness(session, &model.harness_key)?;
        let local_env = session.snapshot.environment_id.as_str();
        let remote_gpu_model = !model.host_environment_id.is_empty()
            && model.host_environment_id != local_env
            && model.host_environment_id != selected_env_id;
        let (environment_id, exec_mode) = if remote_gpu_model {
            (
                model.host_environment_id.clone(),
                v1::RouteExecutionMode::RemoteInferenceLocalExecution,
            )
        } else {
            let env = if !selected_env_id.is_empty() {
                selected_env_id.to_owned()
            } else if !model.host_environment_id.is_empty() {
                model.host_environment_id.clone()
            } else {
                local_env.to_owned()
            };
            (env, v1::RouteExecutionMode::LocalExecution)
        };
        Some(v1::RouteTarget {
            environment_id,
            harness_key: model.harness_key.clone(),
            model_key: model.model_key.clone(),
            pool_key: pool_key.to_owned(),
            effort_key: None,
            execution_mode: Some(exec_mode as i32),
        })
    };

    let default_model = coord_route
        .as_ref()
        .and_then(|view| {
            connected_models
                .iter()
                .copied()
                .find(|m| m.harness_key == view.harness_key && m.model_key == view.model_key)
        })
        .or_else(|| connected_models.first().copied());

    let mut choices = Vec::new();
    if let Some(primary) = default_model {
        let model_label = if primary.label.is_empty() {
            primary.model_key.as_str()
        } else {
            primary.label.as_str()
        };
        choices.push(StartingRouteChoice {
            label: format!("Default · {model_label}"),
            route: build_target(primary),
        });
    } else {
        let fallback_label = coord_route
            .as_ref()
            .map(|r| format!("Default · {}", r.display_pill))
            .unwrap_or_else(|| "Default route".to_owned());
        choices.push(StartingRouteChoice {
            label: fallback_label,
            route: None,
        });
    }

    for model in connected_models {
        if default_model
            .is_some_and(|d| d.harness_key == model.harness_key && d.model_key == model.model_key)
        {
            continue;
        }
        let model_label = if model.label.is_empty() {
            model.model_key.as_str()
        } else {
            model.label.as_str()
        };
        let harness_label = session
            .snapshot
            .harnesses
            .get(&model.harness_key)
            .map(|h| h.label.as_str())
            .filter(|l| !l.is_empty())
            .unwrap_or(model.harness_key.as_str());
        choices.push(StartingRouteChoice {
            label: format!("{model_label} · {harness_label}"),
            route: build_target(model),
        });
    }
    choices
}

fn new_thread_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    input_for(
        NEW_THREAD_INPUT_KEY,
        TextInputConfig::composer("What do you want to work on? (optional)"),
        cx,
    )
}

pub(super) fn sync_new_thread_lifecycle(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let input = new_thread_input(cx);
    let input_id = input.entity_id();

    let need_sub = {
        let store = cx.default_global::<OverlayUiStore>();
        let state = store.sessions.entry(session_id).or_default();
        state
            .new_thread
            .sub
            .as_ref()
            .is_none_or(|(id, _)| *id != input_id)
    };
    if need_sub {
        let sub = cx.subscribe(&input, |session, input, event: &TextInputEvent, cx| {
            if !session.new_thread_popover_open {
                return;
            }
            match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                    let prompt = input.read(cx).text().to_owned();
                    submit_new_thread(session, prompt, cx);
                }
                TextInputEvent::TertiarySubmit => {
                    submit_new_thread(session, String::new(), cx);
                }
                TextInputEvent::Up | TextInputEvent::Down | TextInputEvent::Tab(_) => {}
            }
        });
        let store = cx.default_global::<OverlayUiStore>();
        store.sessions.entry(session_id).or_default().new_thread.sub = Some((input_id, sub));
    }

    let (was_open, last_open_seq) = {
        let store = cx.default_global::<OverlayUiStore>();
        let state = &store.sessions.entry(session_id).or_default().new_thread;
        (state.was_open, state.last_open_seq)
    };
    let current_open_seq = session.new_thread_open_seq();

    if session.new_thread_popover_open && (!was_open || last_open_seq != current_open_seq) {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let store = cx.default_global::<OverlayUiStore>();
        let state = &mut store.sessions.entry(session_id).or_default().new_thread;
        state.was_open = true;
        state.last_open_seq = current_open_seq;
        state.pending_focus = true;
        state.project_index = 0;
        state.worktree_index = 0;
        state.env_index = 0;
        state.route_index = 0;
        state.open_gen = state.open_gen.wrapping_add(1);
    } else if !session.new_thread_popover_open && was_open {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let store = cx.default_global::<OverlayUiStore>();
        let state = &mut store.sessions.entry(session_id).or_default().new_thread;
        state.was_open = false;
        state.last_open_seq = current_open_seq;
        state.pending_focus = false;
    }
}

pub(super) fn submit_new_thread(
    session: &mut DesktopSession,
    prompt: String,
    cx: &mut Context<DesktopSession>,
) {
    if session.new_thread_submitting {
        return;
    }
    let session_id = cx.entity_id();
    let (project_idx, worktree_idx, env_idx, route_idx, submit_open_gen) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().new_thread;
        (
            st.project_index,
            st.worktree_index,
            st.env_index,
            st.route_index,
            st.open_gen,
        )
    };
    let projects = available_projects(session);
    let worktrees = available_worktrees(session);
    let envs = available_environments(session);
    let project = &projects[project_idx % projects.len()];
    let worktree = &worktrees[worktree_idx % worktrees.len()];
    let env = &envs[env_idx % envs.len()];
    let routes = available_starting_routes(session, &env.id);
    let route = routes[route_idx % routes.len()].route.clone();

    let input_for_cb = new_thread_input(cx);
    let visible_draft_at_submit = input_for_cb.read(cx).text().to_owned();
    session.create_thread_with_callback(
        project.id.clone(),
        worktree.policy,
        env.id.clone(),
        prompt,
        route,
        cx,
        move |belongs_to_open, cx| {
            if !belongs_to_open {
                return false;
            }
            let same_open = cx
                .default_global::<OverlayUiStore>()
                .sessions
                .entry(session_id)
                .or_default()
                .new_thread
                .open_gen
                == submit_open_gen;
            if !same_open {
                return false;
            }
            let current = input_for_cb.read(cx).text().to_owned();
            if !should_clear_new_thread_prompt(&current, &visible_draft_at_submit) {
                return false;
            }
            input_for_cb.update(cx, |i, cx| i.sync_external("", cx));
            let store = cx.default_global::<OverlayUiStore>();
            let st = &mut store.sessions.entry(session_id).or_default().new_thread;
            st.was_open = false;
            st.pending_focus = false;
            true
        },
    );
}

pub(super) fn render_new_thread_popover(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let session_id = cx.entity_id();
    let input = new_thread_input(cx);
    let input_focus = input.focus_handle(cx);
    let prompt_empty = input.read(cx).text().trim().is_empty();

    let (project_idx, worktree_idx, env_idx, route_idx, open_gen) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().new_thread;
        (
            st.project_index,
            st.worktree_index,
            st.env_index,
            st.route_index,
            st.open_gen,
        )
    };

    let projects = available_projects(session);
    let worktrees = available_worktrees(session);
    let envs = available_environments(session);
    let project = &projects[project_idx % projects.len()];
    let worktree = &worktrees[worktree_idx % worktrees.len()];
    let env = &envs[env_idx % envs.len()];
    let routes = available_starting_routes(session, &env.id);
    let starting_route = &routes[route_idx % routes.len()];

    let project_count = projects.len();
    let worktree_count = worktrees.len();
    let env_count = envs.len();
    let route_count = routes.len();

    let card_w = NEW_THREAD_W.min((layout.window.w - 32.0).max(320.0));
    let x = ((layout.window.w - card_w) / 2.0).round().max(16.0);
    let y = (layout.window.h * 0.14)
        .max(layout.chrome.bottom() + 16.0)
        .min((layout.window.h - 280.0).max(layout.chrome.bottom() + 12.0))
        .round();

    let chip_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(12.0))
        .pt(px(10.0))
        .pb(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    chip_button(
                        "new-thread-project-chip",
                        "folder-git-2",
                        project.label.clone(),
                        bump,
                    )
                    .tooltip(components::text_tooltip("Click to switch project"))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let store = cx.default_global::<OverlayUiStore>();
                        let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                        st.project_index = (st.project_index + 1) % project_count.max(1);
                        cx.notify();
                    })),
                )
                .child(
                    chip_button(
                        "new-thread-worktree-chip",
                        "git-branch",
                        worktree.label.clone(),
                        bump,
                    )
                    .tooltip(components::text_tooltip("Click to switch worktree policy"))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let store = cx.default_global::<OverlayUiStore>();
                        let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                        st.worktree_index = (st.worktree_index + 1) % worktree_count.max(1);
                        cx.notify();
                    })),
                )
                .child({
                    let env_chip =
                        chip_button("new-thread-env-chip", "monitor", env.label.clone(), bump)
                            .tooltip(components::text_tooltip(
                                "Runs on local host — hand off to remote machines after create",
                            ));
                    if env_count > 1 {
                        env_chip.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            let store = cx.default_global::<OverlayUiStore>();
                            let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                            st.env_index = (st.env_index + 1) % env_count.max(1);
                            cx.notify();
                        }))
                    } else {
                        env_chip.cursor_default()
                    }
                }),
        )
        .child(
            div()
                .id("new-thread-close")
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::HIGHLIGHT))
                .cursor_pointer()
                .tooltip(components::tooltip_with_shortcut("Close", "Esc"))
                .child(components::icon("x", 13.0, theme::MUTED))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.close_new_thread_popover(cx);
                })),
        );

    let focus_for_click = input_focus.clone();
    let prompt_box = div()
        .id("new-thread-prompt-container")
        .mx(px(12.0))
        .mb(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .min_h(px(76.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::INPUT_EDGE)
        .cursor_text()
        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            window.focus(&focus_for_click, cx);
        }))
        .child(input.clone());

    let route_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .pb(px(10.0))
        .child(
            div()
                .id("new-thread-route-chip")
                .flex()
                .flex_row()
                .min_w_0()
                .flex_shrink(1.0)
                .items_center()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .tooltip(components::text_tooltip("Click to cycle starting model"))
                .child(components::icon("cpu", 12.0, theme::ACCENT))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::BODY,
                        starting_route.label.clone(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let store = cx.default_global::<OverlayUiStore>();
                    let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                    st.route_index = (st.route_index + 1) % route_count.max(1);
                    cx.notify();
                })),
        )
        .child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::TERTIARY,
                "Starting model · Change anytime",
            )
            .flex_none()
            .whitespace_nowrap(),
        );

    let input_for_submit = input.clone();
    let submitting = session.new_thread_submitting;
    let primary_label = if submitting {
        "Creating…"
    } else if prompt_empty {
        "Create thread"
    } else {
        "Start thread"
    };

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child({
            let empty_btn = div()
                .id("new-thread-create-empty")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(7.0))
                .child(
                    components::text(
                        theme::size::CHROME + bump,
                        if submitting {
                            theme::DISABLED
                        } else {
                            theme::MUTED
                        },
                        "Create empty",
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(overlay_keycap(shift_chord("↵")));
            if submitting {
                empty_btn
                    .cursor_not_allowed()
                    .tooltip(components::text_tooltip("Creating thread…"))
            } else {
                empty_btn
                    .hover(|s| s.bg(theme::HIGHLIGHT))
                    .cursor_pointer()
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        submit_new_thread(s, String::new(), cx);
                    }))
            }
        })
        .child(if submitting {
            components::disabled_cta(
                "new-thread-submit-pending",
                primary_label,
                "Creating thread…",
            )
            .into_any_element()
        } else {
            components::primary_button("new-thread-submit", primary_label)
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(theme::size::MONO_COUNTER))
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme::ON_PRIMARY.alpha(0.18))
                        .text_color(theme::ON_PRIMARY)
                        .child("↵"),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let prompt = input_for_submit.read(cx).text().to_owned();
                    submit_new_thread(s, prompt, cx);
                }))
                .into_any_element()
        });

    let card = components::l5_surface()
        .id("new-thread-card")
        .w(px(card_w))
        .occlude()
        .flex()
        .flex_col()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(auto_focus_hook(
            input_focus,
            session_id,
            AutoFocusSlot::NewThread,
        ))
        .child(top_highlight_seam())
        .child(chip_row)
        .child(prompt_box)
        .child(route_row)
        .child(footer);

    let animated_card = if cx.reduce_motion() {
        card.into_any_element()
    } else {
        card.with_animation(
            SharedString::from(format!("new-thread-anim-{open_gen}")),
            Animation::new(Duration::from_millis(120)).with_easing(ease_out_quint),
            |el, delta| el.opacity(0.2 + 0.8 * delta).mt(px((1.0 - delta) * 6.0)),
        )
        .into_any_element()
    };

    div()
        .absolute()
        .inset_0()
        .child(
            components::scrim("new-thread-scrim", theme::POPOVER_SCRIM_ALPHA)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.close_new_thread_popover(cx);
                })),
        )
        .child(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(card_w))
                .child(animated_card),
        )
        .into_any_element()
}

fn chip_button(
    id: &'static str,
    icon_name: &'static str,
    label: impl Into<SharedString>,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(8.0))
        .rounded_full()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(components::icon(icon_name, 12.0, theme::MUTED))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::INK, label)
                .font_weight(FontWeight::MEDIUM),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_clear_guard_only_matches_unchanged_submitted_prompt() {
        assert!(should_clear_new_thread_prompt("First draft", "First draft"));
        assert!(should_clear_new_thread_prompt("", ""));
        assert!(!should_clear_new_thread_prompt(
            "Second newer draft",
            "First draft"
        ));
        assert!(!should_clear_new_thread_prompt(
            "Typed while submitting",
            ""
        ));
    }
}
