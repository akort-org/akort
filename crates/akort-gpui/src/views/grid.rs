//! Grid: two to four pinned agents per thread with focus ring, per-pane TextInput, maximize/restore and pop-out.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, Entity, EntityId, FontWeight, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription,
    div, px,
};

use crate::components;
use crate::layout::{LayoutRects, PANEL_TOOLBAR_H};
use crate::session::{DesktopSession, MAX_GRID_PINS, PopoutSurface, ToastKind, WindowKey};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::shortcuts;

#[derive(Default)]
struct GridUiState {
    maximized_agents: HashMap<(bool, String), String>,
    detached_focused_agent: HashMap<String, String>,
    expanded_thoughts: HashSet<String>,
    subscriptions: HashMap<String, (EntityId, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
}

impl Global for GridUiState {}

struct PaneModel {
    id: String,
    thread_id: String,
    title: String,
    role_key: String,
    harness_account: String,
    steer_label: &'static str,
    state: AgentState,
    reconnecting_attempt: Option<u32>,
    stage: String,
    snippet: String,
    thoughts: Option<String>,
    command_chip: String,
}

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

fn steer_mode_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Running | AgentState::NeedsYou | AgentState::Waiting => "Live steer",
        AgentState::Queued | AgentState::Done | AgentState::Stopped | AgentState::Failed => {
            "Restart & steer"
        }
    }
}

fn resolve_harness_account(session: &DesktopSession, agent: &v1::Agent, agent_id: &str) -> String {
    let pin = agent
        .pin_ref
        .as_ref()
        .and_then(|r| session.snapshot.pins.get(&r.id))
        .or_else(|| session.snapshot.pins.get(agent_id))
        .or_else(|| {
            session
                .snapshot
                .pins
                .values()
                .find(|pin| pin.agent_id == agent_id)
        });
    if let Some(pin) = pin {
        if let Some(account) = session.snapshot.accounts.get(&pin.account_key) {
            let harness = session
                .snapshot
                .harnesses
                .get(&account.harness_key)
                .map(|h| h.label.as_str())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| display_harness(&account.harness_key, &pin.account_key));
            if !account.label.trim().is_empty() {
                return format!("{harness} · {}", account.label);
            }
            return harness.to_owned();
        }
        if !pin.account_key.trim().is_empty() {
            return pin.account_key.clone();
        }
        if let Some(route) = pin.route.as_ref() {
            if !route.model_key.trim().is_empty() {
                return route.model_key.clone();
            }
            if !route.harness_key.trim().is_empty() {
                return route.harness_key.clone();
            }
        }
    }
    "Unassigned route".to_owned()
}

fn display_harness<'a>(harness_key: &'a str, account_key: &'a str) -> &'a str {
    let key = if !harness_key.trim().is_empty() {
        harness_key
    } else {
        account_key
    };
    if key.starts_with("claude") {
        "Claude"
    } else if key.starts_with("opencode") {
        "OpenCode"
    } else if key.starts_with("antigravity") {
        "Antigravity"
    } else if key.starts_with("local") {
        "Local /v1"
    } else if key.starts_with("codex") {
        "Codex"
    } else if !key.trim().is_empty() {
        key
    } else {
        "Unassigned"
    }
}

fn stage_label(stage_ref: Option<&v1::Ref>) -> String {
    let Some(r) = stage_ref else {
        return "Unstaged".to_owned();
    };
    let tail = r.id.rsplit('-').next().unwrap_or("");
    let mut chars = tail.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Unstaged".to_owned(),
    }
}

fn latest_transcript_snippet(session: &DesktopSession, thread_id: &str) -> String {
    session
        .snapshot
        .transcript
        .values()
        .rev()
        .filter(|item| item.thread_id == thread_id)
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) if !seg.text.trim().is_empty() => {
                Some(seg.text.clone())
            }
            Some(v1::transcript_item::Body::Tool(tool)) if !tool.summary.trim().is_empty() => {
                Some(format!("{}: {}", tool.tool_key, tool.summary))
            }
            Some(v1::transcript_item::Body::Marker(marker)) if !marker.label.trim().is_empty() => {
                Some(marker.label.clone())
            }
            Some(v1::transcript_item::Body::Spawn(spawn)) if !spawn.title.trim().is_empty() => {
                Some(format!("Spawned {}", spawn.title))
            }
            Some(v1::transcript_item::Body::Approval(approval))
                if !approval.summary.trim().is_empty() =>
            {
                Some(approval.summary.clone())
            }
            Some(v1::transcript_item::Body::Handoff(handoff))
                if !handoff.to_account_key.trim().is_empty() =>
            {
                Some(format!("Handed off to {}", handoff.to_account_key))
            }
            _ => None,
        })
        .unwrap_or_else(|| "No transcript output yet.".to_owned())
}

fn latest_thought_notes(session: &DesktopSession, thread_id: &str) -> Option<String> {
    session
        .snapshot
        .transcript
        .values()
        .rev()
        .filter(|item| item.thread_id == thread_id)
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Marker(marker)) if !marker.label.trim().is_empty() => {
                Some(marker.label.clone())
            }
            Some(v1::transcript_item::Body::Tool(tool)) if !tool.summary.trim().is_empty() => {
                Some(format!("{} · {}", tool.tool_key, tool.summary))
            }
            _ => None,
        })
}

fn pane_activity_chip(session: &DesktopSession, thread_id: &str) -> String {
    let tool_count = session
        .snapshot
        .transcript
        .values()
        .filter(|item| {
            item.thread_id == thread_id
                && matches!(item.body, Some(v1::transcript_item::Body::Tool(_)))
        })
        .count();
    let queued_count = session
        .snapshot
        .queue
        .values()
        .filter(|item| item.thread_id == thread_id)
        .count();
    let tool_word = if tool_count == 1 { "tool" } else { "tools" };
    match (tool_count, queued_count) {
        (0, 0) => "No tool calls yet".to_owned(),
        (t, 0) => format!("{t} {tool_word}"),
        (0, q) => format!("{q} queued"),
        (t, q) => format!("{t} {tool_word} · {q} queued"),
    }
}

fn filter_pinned_ids_for_thread(
    pinned_ids: &[String],
    mission_id: &str,
    mission_of: impl Fn(&str) -> String,
) -> Vec<String> {
    pinned_ids
        .iter()
        .filter(|id| mission_of(id) == mission_id)
        .take(MAX_GRID_PINS)
        .cloned()
        .collect()
}

fn build_pane_models(session: &DesktopSession, mission_id: &str) -> Vec<PaneModel> {
    if mission_id.is_empty() || session.snapshot.agents.is_empty() {
        return Vec::new();
    }
    let ids = filter_pinned_ids_for_thread(&session.pinned_grid_ids, mission_id, |id| {
        session.mission_id_for_agent(id)
    });
    ids.into_iter()
        .filter_map(|id| {
            let agent = session.agent(&id)?;
            let title = if agent.title.trim().is_empty() {
                id.clone()
            } else {
                agent.title.clone()
            };
            let role_key = if agent.role_key.trim().is_empty() {
                "worker".to_owned()
            } else {
                agent.role_key.clone()
            };
            let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting);
            let reconnecting_attempt = theme::reconnecting_overlay(state, agent.overlay.as_ref())
                .map(|_| agent.overlay.as_ref().map_or(1, |o| o.attempt));
            let thread_id = agent.thread_id.clone();
            let snippet = latest_transcript_snippet(session, &thread_id);
            let thoughts = latest_thought_notes(session, &thread_id);
            let command_chip = pane_activity_chip(session, &thread_id);
            let steer_label = steer_mode_label(state);
            Some(PaneModel {
                harness_account: resolve_harness_account(session, agent, &id),
                stage: stage_label(agent.stage_ref.as_ref()),
                snippet,
                thoughts,
                command_chip,
                id,
                thread_id,
                title,
                role_key,
                steer_label,
                state,
                reconnecting_attempt,
            })
        })
        .collect()
}

fn next_unpinned_agent(session: &DesktopSession, mission_id: &str) -> Option<String> {
    if mission_id.is_empty() {
        return None;
    }
    session
        .snapshot
        .agents
        .keys()
        .find(|id| {
            session.mission_id_for_agent(id) == mission_id && !session.pinned_grid_ids.contains(*id)
        })
        .cloned()
}

fn thread_agent_ids(session: &DesktopSession, mission_id: &str) -> Vec<String> {
    if mission_id.is_empty() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for id in session.snapshot.agents.keys() {
        if ids.len() >= MAX_GRID_PINS {
            break;
        }
        if session.mission_id_for_agent(id) == mission_id && !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids.truncate(MAX_GRID_PINS);
    ids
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
        session.send_or_queue_for_target(&target, text, cx);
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
        session.steer_thread(&target, text, cx);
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
                .child(
                    components::text(
                        theme::size::CHROME + bump,
                        theme::INK,
                        format!("Grid · {pin_count} pinned"),
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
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
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .p(px(24.0))
            .child(
                components::text(
                    theme::size::HEADING + bump,
                    theme::INK,
                    "No agents pinned to Grid",
                )
                .font_weight(FontWeight::MEDIUM),
            )
            .child(components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                "Pin two to four active agents in this thread to monitor and steer them side by side.",
            ))
            .child(empty_cta)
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
            .gap(px(10.0))
            .p(px(12.0))
            .overflow_hidden();
        grid_box = grid_box.child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_row()
                .gap(px(10.0))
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
                    .gap(px(10.0))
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

#[allow(clippy::too_many_arguments)]
fn render_pane(
    session: &DesktopSession,
    mission_id: &str,
    detached: bool,
    pane: &PaneModel,
    focused: bool,
    maximized: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let agent_id = pane.id.clone();
    let surface_key = (detached, mission_id.to_owned());

    let thoughts_open = cx
        .try_global::<GridUiState>()
        .is_some_and(|s| s.expanded_thoughts.contains(&pane.id));
    let pane_input =
        ensure_pane_input(session, detached, mission_id, &pane.id, &pane.thread_id, cx);
    let draft_empty = !can_submit_pane_draft(pane_input.read(cx).text());

    let role_tile = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(32.0))
        .rounded(px(6.0))
        .bg(theme::TILE)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(components::icon(
            theme::role_icon_name(&pane.role_key),
            16.0,
            theme::BODY,
        ));

    let title_block = div()
        .flex()
        .flex_col()
        .min_w(px(0.0))
        .flex_1()
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                pane.title.clone(),
            )
            .font_weight(FontWeight::MEDIUM)
            .truncate(),
        )
        .child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::MUTED,
                pane.harness_account.clone(),
            )
            .truncate(),
        );

    let header = if focused {
        let mode_chip = div()
            .flex()
            .items_center()
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .bg(theme::RAISED)
            .border_1()
            .border_color(theme::LINE)
            .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
            .text_color(theme::MUTED)
            .child(pane.steer_label);

        let stage_pill = div()
            .flex()
            .items_center()
            .h(px(20.0))
            .px(px(7.0))
            .rounded_full()
            .bg(theme::TILE)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
            .text_color(theme::BODY)
            .child(pane.stage.clone());

        let popout_mission = mission_id.to_owned();
        let popout_agent = agent_id.clone();
        let popout_btn = div()
            .id(SharedString::from(format!("grid-popout-{agent_id}")))
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.0))
            .rounded(px(5.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Pop out pane"))
            .child(components::icon("external-link", 12.0, theme::MUTED))
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                s.open_or_focus_popout(
                    grid_pane_popout_key(&popout_mission, &popout_agent),
                    window,
                    cx,
                );
            }));

        let unpin_id = agent_id.clone();
        let unpin_surface = surface_key.clone();
        let unpin_btn = components::secondary_button(
            SharedString::from(format!("grid-unpin-{agent_id}")),
            "Unpin",
        )
        .h(px(24.0))
        .px(px(8.0))
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let ui = cx.default_global::<GridUiState>();
            if ui.maximized_agents.get(&unpin_surface).map(String::as_str)
                == Some(unpin_id.as_str())
            {
                ui.maximized_agents.remove(&unpin_surface);
            }
            pin_to_grid_preserving_main_surface(s, detached, &unpin_id, cx);
        }));

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_none();

        if maximized {
            let max_id = agent_id.clone();
            let max_surface = surface_key.clone();
            actions = actions.child(
                components::secondary_button(
                    SharedString::from(format!("grid-max-{agent_id}")),
                    "Restore",
                )
                .h(px(24.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .tooltip(components::text_tooltip("Restore 2×2 grid"))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let ui = cx.default_global::<GridUiState>();
                    if ui.maximized_agents.get(&max_surface).map(String::as_str)
                        == Some(max_id.as_str())
                    {
                        ui.maximized_agents.remove(&max_surface);
                    }
                    cx.notify();
                })),
            );
        } else {
            let max_id = agent_id.clone();
            let max_surface = surface_key.clone();
            actions = actions.child(
                div()
                    .id(SharedString::from(format!("grid-max-{agent_id}")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .rounded(px(5.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                    .cursor_pointer()
                    .tooltip(components::text_tooltip("Maximize pane"))
                    .child(components::icon("maximize-2", 12.0, theme::MUTED))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        cx.default_global::<GridUiState>()
                            .maximized_agents
                            .insert(max_surface.clone(), max_id.clone());
                        cx.notify();
                    })),
            );
        }
        actions = actions.child(popout_btn).child(unpin_btn);

        let header_top = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(role_tile)
            .child(title_block)
            .child(actions);

        let mut header_badges = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(6.0))
            .child(components::status_badge(pane.state));
        if let Some(attempt) = pane.reconnecting_attempt {
            header_badges = header_badges.child(components::reconnecting_badge(Some(attempt)));
        }
        header_badges = header_badges.child(mode_chip).child(stage_pill);

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(header_top)
            .child(header_badges)
    } else {
        let more_focus_id = agent_id.clone();
        let mut right_meta = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_none()
            .child(components::status_badge(pane.state));
        if let Some(attempt) = pane.reconnecting_attempt {
            right_meta = right_meta.child(components::reconnecting_badge(Some(attempt)));
        }
        right_meta = right_meta.child(
            div()
                .id(SharedString::from(format!("grid-more-{agent_id}")))
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(5.0))
                .text_color(theme::TERTIARY)
                .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
                .cursor_pointer()
                .tooltip(components::text_tooltip("Agent actions"))
                .child(components::icon("ellipsis", 14.0, theme::TERTIARY))
                .on_click(cx.listener(move |s, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let pos = event.position();
                    s.open_context_menu_in_window(
                        more_focus_id.clone(),
                        (f32::from(pos.x), f32::from(pos.y)),
                        Some(window.window_handle().window_id()),
                        cx,
                    );
                })),
        );

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .p(px(10.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(role_tile)
            .child(title_block)
            .child(right_meta)
    };

    let command_chip_el = div()
        .flex()
        .items_center()
        .h(px(22.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::LINE)
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            pane.command_chip.clone(),
        ));

    let command_row = if focused && pane.thoughts.is_some() {
        let thoughts_id = agent_id.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(command_chip_el)
            .child(
                div()
                    .id(SharedString::from(format!("grid-thoughts-{agent_id}")))
                    .flex()
                    .items_center()
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(if thoughts_open {
                        theme::TINT
                    } else {
                        theme::TILE
                    })
                    .border_1()
                    .border_color(if thoughts_open {
                        theme::PRIMARY
                    } else {
                        theme::CARD_EDGE
                    })
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .text_color(if thoughts_open {
                        theme::INK
                    } else {
                        theme::MUTED
                    })
                    .cursor_pointer()
                    .child(if thoughts_open {
                        "Activity · Hide"
                    } else {
                        "Activity"
                    })
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let ui = cx.default_global::<GridUiState>();
                        if !ui.expanded_thoughts.remove(&thoughts_id) {
                            ui.expanded_thoughts.insert(thoughts_id.clone());
                        }
                        cx.notify();
                    })),
            )
    } else {
        div()
            .flex()
            .flex_row()
            .items_center()
            .child(command_chip_el)
    };

    let mut body = div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(10.0))
        .overflow_hidden()
        .child(
            div()
                .text_size(theme::type_px(theme::size::CONVERSATION - 0.5, bump))
                .line_height(px(theme::size::CONVERSATION_LINE - 1.0 + bump))
                .text_color(theme::BODY)
                .child(pane.snippet.clone()),
        )
        .child(command_row);

    if focused
        && thoughts_open
        && let Some(notes) = pane.thoughts.as_ref()
    {
        body = body.child(
            div()
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::LINE)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::TERTIARY)
                .child(notes.clone()),
        );
    }

    let composer = if focused {
        let stop_id = agent_id.clone();
        let steer_id = agent_id.clone();
        let steer_mission = mission_id.to_owned();
        let steer_input = pane_input.clone();
        let send_agent = agent_id.clone();
        let send_mission = mission_id.to_owned();
        let send_input = pane_input.clone();

        let send_btn = if draft_empty {
            components::disabled_cta(
                SharedString::from(format!("grid-queue-{agent_id}")),
                "Queue",
                "Type a message to send or queue",
            )
            .h(px(26.0))
            .px(px(12.0))
            .into_any_element()
        } else {
            components::primary_button(
                SharedString::from(format!("grid-queue-{agent_id}")),
                "Queue",
            )
            .h(px(26.0))
            .px(px(12.0))
            .tooltip(components::tooltip_with_shortcut(
                "Send or queue to this agent",
                "↵",
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                send_pane_draft(s, detached, &send_mission, &send_agent, &send_input, cx);
            }))
            .into_any_element()
        };

        let steer_btn = if draft_empty {
            components::disabled_cta(
                SharedString::from(format!("grid-steer-{agent_id}")),
                "Steer",
                "Type a message to steer this agent",
            )
            .h(px(26.0))
            .px(px(10.0))
            .into_any_element()
        } else {
            components::secondary_button(
                SharedString::from(format!("grid-steer-{agent_id}")),
                "Steer",
            )
            .h(px(26.0))
            .px(px(10.0))
            .tooltip(components::tooltip_with_shortcut(
                "Steer this agent now",
                shortcuts::chord("↵"),
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                steer_pane_draft(s, detached, &steer_mission, &steer_id, &steer_input, cx);
            }))
            .into_any_element()
        };

        div()
            .id(SharedString::from(format!("grid-composer-{agent_id}")))
            .flex_none()
            .min_h(px(80.0))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(6.0))
            .p(px(8.0))
            .border_t_1()
            .border_color(theme::LINE)
            .bg(theme::PANEL)
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_h(px(30.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::INPUT_EDGE)
                    .child(div().flex_1().min_w_0().child(pane_input.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                components::danger_button(
                                    SharedString::from(format!("grid-stop-{agent_id}")),
                                    "Stop",
                                )
                                .h(px(26.0))
                                .px(px(10.0))
                                .on_click(cx.listener(
                                    move |s, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        s.stop_agent(&stop_id, cx);
                                    },
                                )),
                            )
                            .child(steer_btn),
                    )
                    .child(send_btn),
            )
    } else {
        let queue_focus_id = agent_id.clone();
        let queue_focus_mission = mission_id.to_owned();
        let focus_input = pane_input.clone();
        let compact_draft = pane_input.read(cx).text().to_owned();
        let compact_focus_id = agent_id.clone();
        let compact_focus_mission = mission_id.to_owned();
        let compact_focus_input = pane_input.clone();
        div()
            .id(SharedString::from(format!("grid-composer-{agent_id}")))
            .flex_none()
            .h(px(44.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .border_t_1()
            .border_color(theme::HAIRLINE)
            .bg(theme::PANEL)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                focus_grid_pane(s, detached, &compact_focus_mission, &compact_focus_id, cx);
                compact_focus_input.update(cx, |i, cx| i.focus(window, cx));
            }))
            .child(
                div()
                    .flex_1()
                    .h(px(26.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            if compact_draft.is_empty() {
                                theme::TERTIARY
                            } else {
                                theme::INK
                            },
                            if compact_draft.is_empty() {
                                "Message agent…".to_owned()
                            } else {
                                compact_draft
                            },
                        )
                        .truncate(),
                    ),
            )
            .child(
                components::secondary_button(
                    SharedString::from(format!("grid-queue-compact-{agent_id}")),
                    "Focus",
                )
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    focus_grid_pane(s, detached, &queue_focus_mission, &queue_focus_id, cx);
                    focus_input.update(cx, |i, cx| i.focus(window, cx));
                })),
            )
    };

    let focus_id = agent_id.clone();
    let card_mission = mission_id.to_owned();
    let card = div()
        .id(SharedString::from(format!("grid-pane-{agent_id}")))
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .overflow_hidden()
        .cursor_pointer()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if detached {
                focus_grid_pane(s, true, &card_mission, &focus_id, cx);
            } else if !s.open_agent_inline_by_id(&focus_id, cx) {
                s.select_agent(Some(focus_id.clone()), cx);
            }
        }))
        .child(header)
        .child(body)
        .child(composer);

    let card = if focused {
        card.border_2().border_color(theme::FOCUS)
    } else {
        card.border_1().border_color(theme::CARD_EDGE)
    };
    card.into_any_element()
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
mod tests {
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn grid_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in ["maximize-2", "external-link", "ellipsis", "ban"] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing grid icon: {path}"
            );
        }
    }

    #[test]
    fn pinned_ids_filtered_strictly_by_thread() {
        let pinned = vec![
            "agent-a1".to_owned(),
            "agent-b1".to_owned(),
            "agent-a2".to_owned(),
            "agent-b2".to_owned(),
        ];
        let thread_a = filter_pinned_ids_for_thread(&pinned, "thread-a", |id| {
            if id.starts_with("agent-a") {
                "thread-a".to_owned()
            } else {
                "thread-b".to_owned()
            }
        });
        assert_eq!(thread_a, vec!["agent-a1", "agent-a2"]);
    }

    #[test]
    fn steer_mode_labels_use_human_copy() {
        assert_eq!(steer_mode_label(AgentState::Running), "Live steer");
        assert_eq!(steer_mode_label(AgentState::NeedsYou), "Live steer");
        assert_eq!(steer_mode_label(AgentState::Queued), "Restart & steer");
        assert_eq!(steer_mode_label(AgentState::Done), "Restart & steer");
    }

    #[test]
    fn grid_production_source_contains_no_atlas_or_codex_north_fixtures() {
        let src = include_str!("grid.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        for forbidden in [
            "shadow::atlas",
            "Atlas",
            "atlas-api",
            "Codex · North",
            "Codex-North",
            "Claude · Team",
            "OpenCode · Lab",
            "Antigravity · Work",
            "AGENT_MAP_VIEW",
            "AGENT_EVENTS",
            "AGENT_REPLAY_TESTS",
            "b21a4dc",
        ] {
            assert!(
                !prod.contains(forbidden),
                "production grid.rs must not contain {forbidden}"
            );
        }
    }

    #[test]
    fn blank_guard_rejects_empty_and_whitespace_drafts() {
        assert!(!can_submit_pane_draft(""));
        assert!(!can_submit_pane_draft("   \n\t  "));
        assert!(can_submit_pane_draft("check replay"));
    }

    #[gpui::test]
    fn grid_receipt_draft_clearing_blank_guard_and_detached_isolation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;

        use akort_client::shadow::atlas::{
            AGENT_CLIENT, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, THREAD_MAP_VIEW,
        };
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
        use gpui::AppContext as _;

        use crate::session::bootstrap_store;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store,
                shadow,
                "shadow",
                mission_id.clone(),
                false,
                cx,
            )
        });

        session.update(cx, |s, cx| {
            s.selected_agent_id = Some(AGENT_CLIENT.to_owned());
            let detached_input =
                ensure_pane_input(s, true, MISSION_LIVE, AGENT_MAP_VIEW, THREAD_MAP_VIEW, cx);

            // Blank drafts must be ignored by both Send and Steer.
            detached_input.update(cx, |ti, cx| ti.sync_external("   \n ", cx));
            send_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
            steer_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));

            // Detached send must NOT immediately clear TextInput and must NOT mutate main selected_agent_id.
            detached_input.update(cx, |ti, cx| ti.sync_external("Keep fallback marker", cx));
            send_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
            assert_eq!(
                detached_input.read(cx).text(),
                "Keep fallback marker",
                "draft must stay intact until receipt confirms"
            );
            assert_eq!(
                s.selected_agent_id.as_deref(),
                Some(AGENT_CLIENT),
                "detached Grid send must not mutate main-window selected_agent_id"
            );
        });

        for _ in 0..10 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
            let cleared = session.read_with(cx, |s, _| s.thread_draft(THREAD_MAP_VIEW).is_empty());
            if cleared {
                break;
            }
        }

        session.update(cx, |s, cx| {
            assert_eq!(
                s.thread_draft(THREAD_MAP_VIEW),
                "",
                "accepted receipt clears store draft via clear_thread_draft_if_unchanged"
            );
            let detached_input =
                ensure_pane_input(s, true, MISSION_LIVE, AGENT_MAP_VIEW, THREAD_MAP_VIEW, cx);
            assert_eq!(
                detached_input.read(cx).text(),
                "",
                "re-sync after accepted receipt clears TextInput"
            );
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));

            // Rejected steer (no active turn) must preserve the draft in TextInput and store.
            let idle_agent = s
                .snapshot
                .agents
                .values()
                .find(|a| !a.thread_id.is_empty() && s.current_turn(&a.thread_id).is_none())
                .map(|a| (a.r#ref.as_ref().unwrap().id.clone(), a.thread_id.clone()));
            let (steer_agent, steer_thread) = idle_agent
                .unwrap_or_else(|| (AGENT_MAP_VIEW.to_owned(), THREAD_MAP_VIEW.to_owned()));
            let steer_input =
                ensure_pane_input(s, true, MISSION_LIVE, &steer_agent, &steer_thread, cx);
            steer_input.update(cx, |ti, cx| ti.sync_external("Steer without turn", cx));
            steer_pane_draft(s, true, MISSION_LIVE, &steer_agent, &steer_input, cx);
            assert_eq!(steer_input.read(cx).text(), "Steer without turn");
            assert_eq!(s.thread_draft(&steer_thread), "Steer without turn");
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));
        });

        for _ in 0..4 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
        }

        session.update(cx, |s, cx| {
            let idle_agent = s
                .snapshot
                .agents
                .values()
                .find(|a| !a.thread_id.is_empty() && s.current_turn(&a.thread_id).is_none())
                .map(|a| (a.r#ref.as_ref().unwrap().id.clone(), a.thread_id.clone()));
            if let Some((steer_agent, steer_thread)) = idle_agent {
                let steer_input =
                    ensure_pane_input(s, true, MISSION_LIVE, &steer_agent, &steer_thread, cx);
                assert_eq!(
                    s.thread_draft(&steer_thread),
                    "Steer without turn",
                    "rejected steer must preserve store draft"
                );
                assert_eq!(
                    steer_input.read(cx).text(),
                    "Steer without turn",
                    "rejected steer must preserve TextInput draft"
                );
            }
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));
        });
    }

    #[gpui::test]
    fn grid_empty_and_live_store_never_emit_atlas_or_codex_north_fixtures(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-live-test".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.agents = Arc::new(BTreeMap::from([(
                "agent-worker-1".to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agent".to_owned(),
                        id: "agent-worker-1".to_owned(),
                        revision: 1,
                        environment_id: "env-live-test".to_owned(),
                    }),
                    title: "Worker One".to_owned(),
                    thread_id: "thread-worker-1".to_owned(),
                    role_key: "worker".to_owned(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                },
            )]));
            snap.missions = Arc::new(BTreeMap::from([(
                "mission-live-1".to_owned(),
                v1::Mission {
                    r#ref: Some(v1::Ref {
                        kind: "mission".to_owned(),
                        id: "mission-live-1".to_owned(),
                        revision: 1,
                        environment_id: "env-live-test".to_owned(),
                    }),
                    root_id: "agent-worker-1".to_owned(),
                    title: "Real Mission".to_owned(),
                    ..Default::default()
                },
            )]));
            s.snapshot = Arc::new(snap);
            s.active_mission_id = "mission-live-1".to_owned();
            s.pinned_grid_ids = vec!["agent-worker-1".to_owned()];
        });

        session.read_with(cx, |s, _| {
            let empty_panes = build_pane_models(s, "");
            assert!(empty_panes.is_empty());

            let panes = build_pane_models(s, "mission-live-1");
            assert_eq!(panes.len(), 1);
            let pane = &panes[0];
            assert_eq!(pane.harness_account, "Unassigned route");
            assert_eq!(pane.snippet, "No transcript output yet.");
            assert_eq!(pane.thoughts, None);
            assert_eq!(pane.command_chip, "No tool calls yet");
            for forbidden in [
                "Codex · North",
                "Codex-North",
                "Claude · Team",
                "OpenCode · Lab",
                "Atlas",
                "atlas-api",
                "b21a4dc",
                "1 command ·",
            ] {
                assert!(!pane.harness_account.contains(forbidden));
                assert!(!pane.snippet.contains(forbidden));
                assert!(!pane.command_chip.contains(forbidden));
            }
        });

        // Adding real pin, account, transcript, tool call, and queue item projects live data.
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.accounts = Arc::new(BTreeMap::from([(
                "acct-live".to_owned(),
                v1::Account {
                    harness_key: "claude".to_owned(),
                    label: "Work Primary".to_owned(),
                    ..Default::default()
                },
            )]));
            snap.pins = Arc::new(BTreeMap::from([(
                "agent-worker-1".to_owned(),
                v1::Pin {
                    agent_id: "agent-worker-1".to_owned(),
                    account_key: "acct-live".to_owned(),
                    ..Default::default()
                },
            )]));
            snap.transcript = Arc::new(BTreeMap::from([
                (
                    "t-1".to_owned(),
                    v1::TranscriptItem {
                        thread_id: "thread-worker-1".to_owned(),
                        ordinal: 1,
                        body: Some(v1::transcript_item::Body::Tool(v1::ToolSummary {
                            tool_key: "cargo_test".to_owned(),
                            summary: "4 tests passed".to_owned(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
                (
                    "t-2".to_owned(),
                    v1::TranscriptItem {
                        thread_id: "thread-worker-1".to_owned(),
                        ordinal: 2,
                        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                            text: "Verified scheduler queue invariants.".to_owned(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
            ]));
            snap.queue = Arc::new(BTreeMap::from([(
                "q-1".to_owned(),
                v1::QueueItem {
                    thread_id: "thread-worker-1".to_owned(),
                    text_preview: "Next check".to_owned(),
                    ..Default::default()
                },
            )]));
            s.snapshot = Arc::new(snap);
        });

        session.read_with(cx, |s, _| {
            let panes = build_pane_models(s, "mission-live-1");
            assert_eq!(panes.len(), 1);
            let pane = &panes[0];
            assert_eq!(pane.harness_account, "Claude · Work Primary");
            assert_eq!(pane.snippet, "Verified scheduler queue invariants.");
            assert_eq!(
                pane.thoughts.as_deref(),
                Some("cargo_test · 4 tests passed")
            );
            assert_eq!(pane.command_chip, "1 tool · 1 queued");
        });
    }
}
