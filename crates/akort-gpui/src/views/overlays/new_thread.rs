use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClickEvent, Context, Entity, EntityId,
    Focusable as _, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, favicon_cache_key};
use crate::layout::LayoutRects;
use crate::perf::ease_out_quint;
use crate::project_icon::{project_wants_favicon, render_project_icon};
use crate::session::{DesktopSession, ThreadLaunch, resolve_agent_route_view};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, radius};
use crate::v1;
use crate::views::shortcuts::shift_chord;

use super::folder_picker;
pub use super::folder_picker::{ProjectChoice, available_projects};
use super::{AutoFocusSlot, OverlayUiStore, auto_focus_hook, overlay_keycap, project_display_name};

pub(super) const NEW_THREAD_W: f32 = 560.0;
pub(super) const NEW_THREAD_INPUT_KEY: &str = "new-thread-prompt";

#[derive(Default)]
pub(super) struct NewThreadState {
    pub(super) was_open: bool,
    pub(super) last_open_seq: u64,
    pub(super) pending_focus: bool,
    pub(super) selected_project_id: Option<String>,
    pub(super) worktree_index: usize,
    pub(super) env_index: usize,
    pub(super) route_index: usize,
    pub(super) selected_folders: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) open_gen: u64,
    pub(super) sub: Option<(EntityId, Subscription)>,
    /// A launch that failed after its popover closed; the next popover starts from it.
    failed_draft: Option<ThreadDraft>,
}

#[derive(Clone)]
struct ThreadDraft {
    prompt: String,
    project_id: Option<String>,
    worktree_index: usize,
    env_index: usize,
    route_index: usize,
    folders: Vec<String>,
}

impl NewThreadState {
    fn select(&mut self, draft: ThreadDraft) {
        self.selected_project_id = draft.project_id;
        self.worktree_index = draft.worktree_index;
        self.env_index = draft.env_index;
        self.route_index = draft.route_index;
        self.selected_folders = draft.folders;
        self.error = None;
    }
}

/// Puts a failed draft back: into a blank open popover, else into the next one opened.
fn keep_failed_draft(draft: ThreadDraft, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let input = new_thread_input(cx);
    let blank = input.read(cx).text().trim().is_empty();
    let prompt = draft.prompt.clone();
    let store = cx.default_global::<OverlayUiStore>();
    let state = &mut store.sessions.entry(session_id).or_default().new_thread;
    if state.was_open && blank {
        state.select(draft);
        input.update(cx, |i, cx| i.sync_external(&prompt, cx));
    } else {
        state.failed_draft = Some(draft);
    }
    cx.notify();
}

pub(crate) fn should_clear_new_thread_prompt(current_prompt: &str, submitted_prompt: &str) -> bool {
    current_prompt == submitted_prompt
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorktreeChoice {
    pub(crate) label: String,
    pub(crate) policy: v1::WorktreePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvChoice {
    pub(crate) id: String,
    pub(crate) label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StartingRouteChoice {
    pub(crate) label: String,
    pub(crate) route: Option<v1::RouteTarget>,
}

pub fn selected_new_thread_project_id(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> String {
    let session_id = cx.entity_id();
    let pinned = cx
        .default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .new_thread
        .selected_project_id
        .clone();
    pinned.unwrap_or_else(|| {
        available_projects(session)
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_default()
    })
}

pub fn selected_new_thread_folders(cx: &mut Context<DesktopSession>) -> Vec<String> {
    let session_id = cx.entity_id();
    cx.default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .new_thread
        .selected_folders
        .clone()
}

pub fn new_thread_error(cx: &mut Context<DesktopSession>) -> Option<String> {
    let session_id = cx.entity_id();
    cx.default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .new_thread
        .error
        .clone()
}

pub fn toggle_new_thread_folder(folder_path: &str, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let store = cx.default_global::<OverlayUiStore>();
    let st = &mut store.sessions.entry(session_id).or_default().new_thread;
    folder_picker::toggle_folder_selection(&mut st.selected_folders, folder_path);
    st.error = None;
    cx.notify();
}

pub(crate) fn available_worktrees(_session: &DesktopSession) -> Vec<WorktreeChoice> {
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

pub(crate) fn available_environments(session: &DesktopSession) -> Vec<EnvChoice> {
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

pub(crate) fn available_starting_routes(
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

    let opening =
        session.new_thread_popover_open && (!was_open || last_open_seq != current_open_seq);
    let initial_override =
        session.new_thread_popover_open && session.new_thread_initial_project_id.is_some();

    if opening || initial_override {
        let projects = available_projects(session);
        let requested_id = session
            .new_thread_initial_project_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if session.new_thread_initial_project_id.is_some() {
            let session_weak = cx.weak_entity();
            let expected_seq = current_open_seq;
            cx.defer(move |cx| {
                let _ = session_weak.update(cx, |s, _| {
                    if s.new_thread_open_seq() == expected_seq {
                        s.new_thread_initial_project_id = None;
                    }
                });
            });
        }
        let kept = opening
            .then(|| {
                cx.default_global::<OverlayUiStore>()
                    .sessions
                    .entry(session_id)
                    .or_default()
                    .new_thread
                    .failed_draft
                    .take_if(|draft| requested_id.is_none() || draft.project_id == requested_id)
            })
            .flatten();
        if opening {
            let prompt = kept.as_ref().map_or("", |draft| draft.prompt.as_str());
            input.update(cx, |i, cx| i.sync_external(prompt, cx));
        }
        let store = cx.default_global::<OverlayUiStore>();
        let state = &mut store.sessions.entry(session_id).or_default().new_thread;
        if opening {
            state.was_open = true;
            state.last_open_seq = current_open_seq;
            state.pending_focus = true;
            state.selected_project_id =
                requested_id.or_else(|| projects.first().map(|p| p.id.clone()));
            state.worktree_index = 0;
            state.env_index = 0;
            state.route_index = 0;
            state.selected_folders.clear();
            state.error = None;
            state.open_gen = state.open_gen.wrapping_add(1);
            if let Some(draft) = kept {
                state.select(draft);
            }
        } else if let Some(pid) = requested_id {
            state.selected_project_id = Some(pid);
            state.selected_folders.clear();
            state.error = None;
        }
    } else if !session.new_thread_popover_open && was_open {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let store = cx.default_global::<OverlayUiStore>();
        let state = &mut store.sessions.entry(session_id).or_default().new_thread;
        state.was_open = false;
        state.last_open_seq = current_open_seq;
        state.pending_focus = false;
        state.selected_project_id = None;
        state.selected_folders.clear();
        state.error = None;
    }
}

pub fn submit_new_thread(
    session: &mut DesktopSession,
    prompt: String,
    cx: &mut Context<DesktopSession>,
) {
    if session.new_thread_submitting {
        return;
    }
    let session_id = cx.entity_id();
    let (selected_project_id, worktree_idx, env_idx, route_idx, selected_folders, submit_open_gen) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().new_thread;
        (
            st.selected_project_id.clone(),
            st.worktree_index,
            st.env_index,
            st.route_index,
            st.selected_folders.clone(),
            st.open_gen,
        )
    };
    let projects = available_projects(session);
    let (project, target_folders) = match folder_picker::validate_submission_selection(
        &projects,
        selected_project_id.as_deref(),
        &selected_folders,
    ) {
        Ok(valid) => valid,
        Err(msg) => {
            let store = cx.default_global::<OverlayUiStore>();
            store
                .sessions
                .entry(session_id)
                .or_default()
                .new_thread
                .error = Some(msg);
            cx.notify();
            return;
        }
    };
    let worktrees = available_worktrees(session);
    let envs = available_environments(session);
    let worktree = &worktrees[worktree_idx % worktrees.len()];
    let env = &envs[env_idx % envs.len()];
    let routes = available_starting_routes(session, &env.id);
    let route = routes[route_idx % routes.len()].route.clone();
    {
        let store = cx.default_global::<OverlayUiStore>();
        store
            .sessions
            .entry(session_id)
            .or_default()
            .new_thread
            .error = None;
    }

    let input_for_cb = new_thread_input(cx);
    let visible_draft_at_submit = input_for_cb.read(cx).text().to_owned();
    let draft = ThreadDraft {
        prompt: visible_draft_at_submit.clone(),
        project_id: Some(project.id.clone()),
        worktree_index: worktree_idx,
        env_index: env_idx,
        route_index: route_idx,
        folders: selected_folders,
    };
    session.create_thread_with_folders_and_callback(
        project.id.clone(),
        worktree.policy,
        env.id.clone(),
        prompt,
        route,
        target_folders,
        cx,
        move |launch, cx| {
            match launch {
                ThreadLaunch::Accepted => {}
                ThreadLaunch::Failed {
                    form_open: false, ..
                } if !draft.prompt.trim().is_empty() => {
                    keep_failed_draft(draft, cx);
                    return false;
                }
                ThreadLaunch::Detached | ThreadLaunch::Failed { .. } => return false,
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
            st.selected_project_id = None;
            st.selected_folders.clear();
            st.error = None;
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

    let (
        selected_project_id,
        worktree_idx,
        env_idx,
        route_idx,
        selected_folders,
        inline_error,
        open_gen,
    ) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().new_thread;
        (
            st.selected_project_id.clone(),
            st.worktree_index,
            st.env_index,
            st.route_index,
            st.selected_folders.clone(),
            st.error.clone(),
            st.open_gen,
        )
    };

    let projects = available_projects(session);
    let worktrees = available_worktrees(session);
    let envs = available_environments(session);
    let project =
        folder_picker::resolve_selected_project(&projects, selected_project_id.as_deref());
    let worktree = &worktrees[worktree_idx % worktrees.len()];
    let env = &envs[env_idx % envs.len()];
    let routes = available_starting_routes(session, &env.id);
    let starting_route = &routes[route_idx % routes.len()];

    let (project_label, project_icon_tile) = if let Some(proj) = project {
        let favicon = if project_wants_favicon(proj.settings.as_ref()) {
            let path = proj
                .settings
                .as_ref()
                .map_or("", |s| s.favicon_path.as_str());
            let key = favicon_cache_key(proj.revision, path);
            FaviconCache::ensure_loaded(&proj.id, &key, session, cx)
        } else {
            None
        };
        (
            proj.label.clone(),
            render_project_icon(&proj.label, proj.settings.as_ref(), favicon, 16.0)
                .into_any_element(),
        )
    } else {
        (
            "Project unavailable — pick an active project".to_owned(),
            components::icon("circle-x", 13.0, theme::DANGER).into_any_element(),
        )
    };

    let next_pid = folder_picker::next_project_id(&projects, selected_project_id.as_deref());
    let worktree_count = worktrees.len();
    let env_count = envs.len();
    let route_count = routes.len();

    let card_w = NEW_THREAD_W.min((layout.window.w - 32.0).max(320.0));
    let title_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .pl(px(16.0))
        .pr(px(12.0))
        .pt(px(12.0))
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "New thread")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            components::icon_button("new-thread-close", "x", false)
                .tooltip(components::tooltip_with_shortcut("Close", "Esc"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.close_new_thread_popover(cx);
                })),
        );

    let chip_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .px(px(16.0))
        .py(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("new-thread-project-chip")
                        .debug_selector(|| "new-thread-project-chip".to_owned())
                        .flex()
                        .flex_row()
                        .flex_none()
                        .items_center()
                        .gap(px(5.0))
                        .h(px(24.0))
                        .pl(px(4.0))
                        .pr(px(8.0))
                        .rounded_full()
                        .bg(if project.is_some() {
                            theme::PANEL
                        } else {
                            theme::STATUS_RED
                        })
                        .border_1()
                        .border_color(if project.is_some() {
                            theme::CARD_EDGE.hsla()
                        } else {
                            theme::DANGER.alpha(0.55)
                        })
                        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                        .cursor_pointer()
                        .tooltip(components::text_tooltip(if project.is_some() {
                            "Click to switch project".to_owned()
                        } else {
                            selected_project_id
                                .as_deref()
                                .map(|id| {
                                    format!(
                                        "{} is unavailable — click to pick an active project",
                                        project_display_name(id)
                                    )
                                })
                                .unwrap_or_else(|| "Click to pick an active project".to_owned())
                        }))
                        .child(project_icon_tile)
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                if project.is_some() {
                                    theme::INK
                                } else {
                                    theme::DANGER
                                },
                                project_label,
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            s.new_thread_initial_project_id = None;
                            let store = cx.default_global::<OverlayUiStore>();
                            let st = &mut store.sessions.entry(session_id).or_default().new_thread;
                            st.selected_project_id = next_pid.clone();
                            st.selected_folders.clear();
                            st.error = None;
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
        );

    let focus_for_click = input_focus.clone();
    let prompt_box = div()
        .id("new-thread-prompt-container")
        .mx(px(16.0))
        .mb(px(12.0))
        .px(px(12.0))
        .py(px(10.0))
        .min_h(px(96.0))
        .rounded(px(radius::INPUT))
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
        .px(px(16.0))
        .pb(px(12.0))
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
                .rounded_full()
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
                "You can change the model anytime",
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
        .px(px(16.0))
        .py(px(12.0))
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
                .rounded(px(radius::BTN))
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
                        .rounded(px(radius::CHIP))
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

    let mut card = components::l6_surface()
        .id("new-thread-card")
        .debug_selector(|| "new-thread-card".to_owned())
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
        .child(title_row)
        .child(chip_row);
    if let Some(proj) = project
        && !proj.tracked_folders.is_empty()
    {
        card = card.child(folder_picker::render_folder_picker(
            session_id,
            &proj.tracked_folders,
            &selected_folders,
            bump,
            cx,
        ));
    }
    card = card.child(prompt_box).child(route_row);
    if let Some(err) = inline_error {
        card = card.child(folder_picker::render_inline_error(err, bump));
    }
    let card = card.child(footer);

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
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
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
