//! Plan node cards.

use gpui::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px,
};

use super::PLAN_CARD_W;
use super::badges::{is_node_design_blocked, node_wave4_badges_for_mission};
use super::labels::{plan_kind_label, plan_node_title};
use super::locks::node_has_file_conflict;
use super::pipelining;
use super::readiness::lane_untriaged_count;
use super::ui_state::plan_ui_state;
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::perf::Lod;
use akort_ui_kit::theme::{self, AgentState, Token};
use akort_ui_session::design_gates;
use akort_ui_session::session::DesktopSession;

/// Edges stay neutral unless the node is waiting for the owner.
pub fn dag_card_border_color(
    state: AgentState,
    is_conflict: bool,
    has_design_block: bool,
) -> Token {
    if is_conflict || has_design_block || state == AgentState::NeedsYou {
        theme::BORDER_AMBER
    } else {
        theme::CARD_EDGE
    }
}

/// The one status a node shows, shared by the canvas and the list.
pub(super) struct NodeStatus {
    pub(super) state: AgentState,
    pub(super) label: String,
    pub(super) fg: Token,
    pub(super) fill: Token,
}

impl NodeStatus {
    fn of(state: AgentState, label: impl Into<String>, tone: AgentState) -> Self {
        Self {
            state,
            label: label.into(),
            fg: tone.color(),
            fill: tone.fill(),
        }
    }

    pub(super) fn pill(&self, bump: f32) -> Div {
        components::state_pill_scaled(self.label.clone(), self.fg, self.fill, bump)
    }
}

pub(super) fn node_status(session: &DesktopSession, node: &v1::PlanNode) -> NodeStatus {
    let kind = node.kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok());
    let owner = session
        .agent(&node.owner)
        .and_then(DesktopSession::agent_state);
    let approved = node.verdict == Some(v1::Verdict::Approve as i32);

    if node_has_file_conflict(&session.snapshot, &node.id) {
        return NodeStatus::of(AgentState::Failed, "File conflict", AgentState::Failed);
    }
    if approved {
        let label = match kind {
            Some(v1::PlanNodeKind::Seam) => "Verified",
            Some(v1::PlanNodeKind::Review) => "Passed",
            _ => "Approved",
        };
        let state = if kind == Some(v1::PlanNodeKind::Seam) {
            AgentState::Done
        } else {
            owner.unwrap_or(AgentState::Done)
        };
        return NodeStatus::of(state, label, AgentState::Running);
    }
    if kind == Some(v1::PlanNodeKind::Decision) {
        return NodeStatus::of(AgentState::NeedsYou, "Needs you", AgentState::NeedsYou);
    }
    if node
        .exclusive_resource
        .as_deref()
        .is_some_and(|res| !res.is_empty())
    {
        let state = owner.unwrap_or(AgentState::Queued);
        return NodeStatus::of(state, state.label(), state);
    }
    if kind == Some(v1::PlanNodeKind::Hotfix) {
        return NodeStatus::of(
            owner.unwrap_or(AgentState::Waiting),
            "In review",
            AgentState::Waiting,
        );
    }
    let state = owner.unwrap_or(AgentState::Waiting);
    NodeStatus::of(state, state.label(), state)
}

/// Everything beyond the status, as one quiet line that may truncate.
pub(super) fn node_notes(session: &DesktopSession, node: &v1::PlanNode) -> String {
    node_notes_for_mission(session, &session.active_mission_id, node, false)
}

fn node_notes_for_mission(
    session: &DesktopSession,
    mission_id: &str,
    node: &v1::PlanNode,
    gates_stale: bool,
) -> String {
    let mut notes: Vec<String> = Vec::new();
    let untriaged = lane_untriaged_count(session, &node.id);
    if untriaged > 0 {
        let noun = if untriaged == 1 {
            "follow-up"
        } else {
            "follow-ups"
        };
        notes.push(format!("{untriaged} {noun}"));
    }
    notes.extend(
        node_wave4_badges_for_mission(&session.snapshot, mission_id, node, gates_stale)
            .into_iter()
            .map(|badge| badge.label),
    );
    if let Some(sha) = node.reviewed_sha.as_deref().filter(|s| !s.is_empty()) {
        notes.push(sha.chars().take(7).collect());
    }
    notes.join(" · ")
}

pub(super) fn render_dag_card(
    session: &DesktopSession,
    mission_id: &str,
    node: &v1::PlanNode,
    (card_w, card_h): (f32, f32),
    lod: Lod,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let title = plan_node_title(node);
    let status = node_status(session, node);
    let is_conflict = node_has_file_conflict(&session.snapshot, &node.id);
    let has_design_block = is_node_design_blocked(&session.snapshot, mission_id, &node.id);
    let gates_stale = design_gates::status(session, mission_id, cx).stale;
    let selected = plan_ui_state().lock().selected_lane_id.as_deref() == Some(node.id.as_str());
    let (fill, edge) = if selected {
        (theme::TINT, theme::BORDER_PRIMARY)
    } else {
        (
            theme::PANEL,
            dag_card_border_color(status.state, is_conflict, has_design_block),
        )
    };
    let marks = pipelining::card_marks(mission_id, &node.id, lod, bump, cx);
    let selector = format!("plan-node-card-{}", node.id);
    let owner_id = node.owner.clone();
    let click_node_id = node.id.clone();
    let radius = (theme::radius::CARD * card_w / PLAN_CARD_W)
        .clamp(theme::radius::CHIP, theme::radius::CARD);

    let base = components::card()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .w(px(card_w))
        .h(px(card_h))
        .rounded(px(radius))
        .bg(fill)
        .border_color(edge)
        .when(!selected, |card| {
            card.hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        })
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
        )
        .on_click(cx.listener(move |session, _, _, cx| {
            plan_ui_state().lock().select_node(&click_node_id);
            session.open_agent_inline_by_id(&owner_id, cx);
        }));

    let content = match lod {
        Lod::Micro => div()
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .px(px(6.0))
            .gap(px(4.0))
            .child(div().flex_none().size(px(6.0)).rounded_full().bg(status.fg))
            .child(
                components::text(theme::size::MONO_COUNTER + bump, theme::INK, title)
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
            .children(marks.badge),
        Lod::Compact => div()
            .flex_1()
            .flex()
            .flex_col()
            .justify_center()
            .px(px(10.0))
            .gap(px(6.0))
            .child(components::title(theme::size::CHROME + bump, title).truncate())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .children(marks.badge)
                    .child(match marks.reconcile {
                        Some(button) => button,
                        None => status.pill(bump).into_any_element(),
                    }),
            ),
        Lod::Full => {
            let owner = session.agent(&node.owner).map(|a| a.title.clone());
            let owner =
                owner.filter(|name| !name.is_empty() && *name != title && marks.badge.is_none());
            let notes = marks.reconcile.is_none().then(|| {
                components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    node_notes_for_mission(session, mission_id, node, gates_stale),
                )
                .flex_1()
                .min_w_0()
                .truncate()
            });
            div()
                .flex_1()
                .flex()
                .flex_col()
                .justify_between()
                .px(px(13.0))
                .py(px(11.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            components::text(
                                theme::size::TRAY_LABEL + bump,
                                theme::TERTIARY,
                                plan_kind_label(node.kind),
                            )
                            .flex_none(),
                        )
                        .children(owner.map(|name| {
                            components::text(theme::size::TRAY_LABEL + bump, theme::TERTIARY, name)
                                .min_w_0()
                                .truncate()
                        }))
                        .children(marks.badge),
                )
                .child(components::title(theme::size::NODE_TITLE + bump, title).truncate())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .map(|row| match marks.reconcile {
                            Some(button) => row
                                .child(
                                    div()
                                        .flex()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(status.pill(bump)),
                                )
                                .child(button),
                            None => row.child(status.pill(bump)).children(notes),
                        }),
                )
        }
    };
    base.child(content).into_any_element()
}
