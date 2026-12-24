//! Grid: two to four pinned agents per thread with focus ring, per-pane TextInput, maximize/restore and pop-out.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, Entity, EntityId, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

mod composer;
mod model;
mod pane;

use model::{PaneModel, build_pane_models, next_unpinned_agent, thread_agent_ids};
#[cfg(test)]
use model::{filter_pinned_ids_for_thread, steer_mode_label};
use pane::render_pane;

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutRects, PANEL_TOOLBAR_H};
use akort_ui_kit::shortcuts;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::{
    DesktopSession, MAX_GRID_PINS, PopoutSurface, ToastKind, WindowKey,
};

#[derive(Default)]
struct GridUiState {
    maximized_agents: HashMap<(bool, String), String>,
    detached_focused_agent: HashMap<String, String>,
    expanded_thoughts: HashSet<String>,
    subscriptions: HashMap<String, (EntityId, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
}

impl Global for GridUiState {}

fn pane_input_key(detached: bool, mission_id: &str, agent_id: &str) -> String {
    if detached {
        format!("grid-draft:detached:{mission_id}:{agent_id}")
    } else {
        format!("grid-draft:main:{agent_id}")
    }
}

fn can_submit_pane_draft(text: &str) -> bool {
    !text.trim().is_empty()
}

fn focus_grid_pane(
    session: &mut DesktopSession,
    detached: bool,
    mission_id: &str,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if detached {
        cx.default_global::<GridUiState>()
            .detached_focused_agent
            .insert(mission_id.to_owned(), agent_id.to_owned());
        cx.notify();
    } else {
        session.select_agent(Some(agent_id.to_owned()), cx);
    }
}

fn pin_to_grid_preserving_main_surface(
    session: &mut DesktopSession,
    detached: bool,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if detached {
        let prev_selected = session.selected_agent_id.clone();
        let prev_tab = session.active_tab;
        let prev_prev_tab = session.previous_tab;
        let prev_inline = session.inline_agent.clone();
        let prev_collapsed = session.panel_collapsed;
        let _ = session.pin_to_grid(agent_id, cx);
        session.selected_agent_id = prev_selected;
        session.active_tab = prev_tab;
        session.previous_tab = prev_prev_tab;
        session.inline_agent = prev_inline;
        session.panel_collapsed = prev_collapsed;
        cx.notify();
    } else {
        let _ = session.pin_to_grid(agent_id, cx);
    }
}

fn send_pane_draft(
    session: &mut DesktopSession,
    detached: bool,
    mission_id: &str,
    agent_id: &str,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) {
    let text = input.read(cx).text().to_owned();
    if !can_submit_pane_draft(&text) {
        return;
    }
    if let Some(target) = session.resolve_agent_target(agent_id) {
        if detached {
            cx.default_global::<GridUiState>()
                .detached_focused_agent
                .insert(mission_id.to_owned(), agent_id.to_owned());
        } else {
            session.selected_agent_id = Some(agent_id.to_owned());
        }
        let key = pane_input_key(detached, mission_id, agent_id);
        cx.default_global::<GridUiState>()
            .last_synced_drafts
            .insert(key, text.clone());
        session.set_thread_draft(&target.thread_id, text.clone(), cx);
        session.submit_pane_draft(&target, &text, false, cx);
    } else {
        session.push_toast(
            ToastKind::Error,
            "Unable to send message",
            Some(SharedString::from(format!(
                "Agent {agent_id} is unavailable"
            ))),
            None,
            None,
            None,
            cx,
        );
    }
}

fn steer_pane_draft(
    session: &mut DesktopSession,
    detached: bool,
    mission_id: &str,
    agent_id: &str,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) {
    let text = input.read(cx).text().to_owned();
    if !can_submit_pane_draft(&text) {
        return;
    }
    if let Some(target) = session.resolve_agent_target(agent_id) {
        if detached {
            cx.default_global::<GridUiState>()
                .detached_focused_agent
                .insert(mission_id.to_owned(), agent_id.to_owned());
        } else {
            session.selected_agent_id = Some(agent_id.to_owned());
        }
        let key = pane_input_key(detached, mission_id, agent_id);
        cx.default_global::<GridUiState>()
            .last_synced_drafts
            .insert(key, text.clone());
        session.set_thread_draft(&target.thread_id, text.clone(), cx);
        session.submit_pane_draft(&target, &text, true, cx);
    } else {
        session.push_toast(
            ToastKind::Error,
            "Unable to steer agent",
            Some(SharedString::from(format!(
                "Agent {agent_id} is unavailable"
            ))),
            None,
            None,
            None,
            cx,
        );
    }
}

fn ensure_pane_input(
    session: &DesktopSession,
    detached: bool,
    mission_id: &str,
    agent_id: &str,
    thread_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let key = pane_input_key(detached, mission_id, agent_id);
    let input = text_input::input_for(&key, TextInputConfig::composer("Message agent…"), cx);

    let ext_draft = session.thread_draft(thread_id);
    let needs_sync = cx
        .try_global::<GridUiState>()
        .and_then(|s| s.last_synced_drafts.get(&key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        input.update(cx, |ti, cx| ti.sync_external(&ext_draft, cx));
        cx.default_global::<GridUiState>()
            .last_synced_drafts
            .insert(key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<GridUiState>()
        .and_then(|s| s.subscriptions.get(&key))
        .is_none_or(|(id, _)| *id != entity_id);
    if needs_sub {
        let agent_for_sub = agent_id.to_owned();
        let mission_for_sub = mission_id.to_owned();
        let thread_for_sub = thread_id.to_owned();
        let key_for_sub = key.clone();
        let input_for_sub = input.clone();
        let sub = cx.subscribe(&input, move |session, _entity, event, cx| match event {
            TextInputEvent::Change(text) => {
                cx.default_global::<GridUiState>()
                    .last_synced_drafts
                    .insert(key_for_sub.clone(), text.clone());
                let resolved_thread = session
                    .resolve_agent_target(&agent_for_sub)
                    .map(|t| t.thread_id)
                    .unwrap_or_else(|| thread_for_sub.clone());
                session.set_thread_draft(&resolved_thread, text.clone(), cx);
            }
            TextInputEvent::Submit => send_pane_draft(
                session,
                detached,
                &mission_for_sub,
                &agent_for_sub,
                &input_for_sub,
                cx,
            ),
            TextInputEvent::SecondarySubmit => steer_pane_draft(
                session,
                detached,
                &mission_for_sub,
                &agent_for_sub,
                &input_for_sub,
                cx,
            ),
            _ => {}
        });
        cx.default_global::<GridUiState>()
            .subscriptions
            .insert(key, (entity_id, sub));
    }
    input
}

pub fn grid_pane_popout_key(mission_id: &str, agent_id: &str) -> WindowKey {
    WindowKey {
        mission_id: mission_id.to_owned(),
        surface: PopoutSurface::Agent,
        target_id: agent_id.to_owned(),
    }
}

/// Fills `layout.panel` (36px toolbar + 2x2 pinned agent grid).
pub fn render_grid(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_grid_inner(session, &session.active_mission_id, layout, false, cx)
}

/// Renders the Grid bound to `mission_id` so detached Grid pop-outs stay pinned to their thread.
pub fn render_grid_for_mission(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_grid_inner(session, mission_id, layout, true, cx)
}

fn render_grid_inner(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    detached: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let panes = build_pane_models(session, mission_id);
    session.follow_grid_turns(
        detached.then(|| mission_id.to_owned()),
        panes.iter().map(|p| (p.id.as_str(), p.thread_id.as_str())),
    );
    let pin_count = panes.len();
    let surface_key = (detached, mission_id.to_owned());
    let maximized_id = cx
        .try_global::<GridUiState>()
        .and_then(|s| s.maximized_agents.get(&surface_key).cloned())
        .filter(|id| panes.iter().any(|p| &p.id == id));

    let active_focus_candidate = if detached {
        cx.try_global::<GridUiState>()
            .and_then(|s| s.detached_focused_agent.get(mission_id).cloned())
    } else {
        session.selected_agent_id.clone()
    };
    let focused_id = active_focus_candidate
        .filter(|id| panes.iter().any(|p| &p.id == id))
        .or_else(|| panes.first().map(|p| p.id.clone()));

    let can_pin = pin_count < MAX_GRID_PINS && next_unpinned_agent(session, mission_id).is_some();

    let mut toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PANEL_TOOLBAR_H))
        .px(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::BG)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    format!("{pin_count} of {MAX_GRID_PINS} pinned"),
                ))
                .when_some(maximized_id.clone(), |el, _| {
                    el.child(components::pill_chip("Maximized", true))
                }),
        );

    let mut right_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if maximized_id.is_some() {
        let restore_key = surface_key.clone();
        right_actions = right_actions.child(
            components::secondary_button("grid-restore-all", "Restore 2×2")
                .h(px(26.0))
                .tooltip(components::text_tooltip("Restore 2×2 grid"))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.default_global::<GridUiState>()
                        .maximized_agents
                        .remove(&restore_key);
                    cx.notify();
                })),
        );
    }
    let pin_mission_id = mission_id.to_owned();
    right_actions = right_actions.child(if can_pin {
        components::secondary_button("grid-pin-agent", "Pin agent")
            .h(px(26.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if let Some(next) = next_unpinned_agent(s, &pin_mission_id) {
                    pin_to_grid_preserving_main_surface(s, detached, &next, cx);
                    if detached {
                        focus_grid_pane(s, true, &pin_mission_id, &next, cx);
                    }
                }
            }))
            .into_any_element()
    } else {
        components::disabled_cta(
            "grid-pin-agent",
            "Pin agent",
            if pin_count >= MAX_GRID_PINS {
                "Grid is full (4 panes maximum)"
            } else {
                "No additional agents available in this thread"
            },
        )
        .h(px(26.0))
        .into_any_element()
    });
    toolbar = toolbar.child(right_actions);

    let mission_for_empty = mission_id.to_owned();
    let body = if panes.is_empty() {
        let available = thread_agent_ids(session, mission_id);
        let empty_cta = if available.is_empty() {
            components::disabled_cta(
                "grid-restore-defaults",
                "Pin thread agents",
                "No agents in this thread yet",
            )
            .into_any_element()
        } else {
            components::primary_button("grid-restore-defaults", "Pin thread agents")
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let ids = thread_agent_ids(s, &mission_for_empty);
                    for id in &ids {
                        if !s.is_pinned_to_grid(id) {
                            pin_to_grid_preserving_main_surface(s, detached, id, cx);
                        }
                    }
                    if let Some(first) = ids.first() {
                        focus_grid_pane(s, detached, &mission_for_empty, first, cx);
                    }
                }))
                .into_any_element()
        };
        components::empty_state(
            "grid-2x2",
            "No agents pinned",
            "Pin two to four agents to watch and steer them side by side.",
        )
        .child(div().pt(px(8.0)).child(empty_cta))
    } else if let Some(max_id) = maximized_id {
        let pane = panes.into_iter().find(|p| p.id == max_id);
        div()
            .flex_1()
            .flex()
            .flex_col()
            .p(px(12.0))
            .overflow_hidden()
            .when_some(pane, |el, p| {
                el.child(render_pane(
                    session, mission_id, detached, &p, true, true, bump, cx,
                ))
            })
    } else {
        let mut iter = panes.into_iter();
        let top_row: Vec<PaneModel> = iter.by_ref().take(2).collect();
        let bottom_row: Vec<PaneModel> = iter.take(2).collect();
        let mut grid_box = div()
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .p(px(12.0))
            .overflow_hidden();
        grid_box = grid_box.child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_row()
                .gap(px(12.0))
                .children(top_row.into_iter().map(|pane| {
                    let focused = focused_id.as_deref() == Some(pane.id.as_str());
                    render_pane(
                        session, mission_id, detached, &pane, focused, false, bump, cx,
                    )
                })),
        );
        if !bottom_row.is_empty() {
            grid_box = grid_box.child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .gap(px(12.0))
                    .children(bottom_row.into_iter().map(|pane| {
                        let focused = focused_id.as_deref() == Some(pane.id.as_str());
                        render_pane(
                            session, mission_id, detached, &pane, focused, false, bump, cx,
                        )
                    })),
            );
        }
        grid_box
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(body)
        .into_any_element()
}

trait FluentWhenSome: Sized {
    fn when_some<T>(self, option: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match option {
            Some(value) => f(self, value),
            None => self,
        }
    }
}

impl<E> FluentWhenSome for E {}

#[cfg(test)]
mod tests;
