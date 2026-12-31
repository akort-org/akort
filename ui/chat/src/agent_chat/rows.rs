//! Tool, worker, approval, marker and evidence rows shared by both conversations.

use gpui::{Div, Stateful};

use super::message::{inset, time_label};
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_kit::theme::radius;

fn row_shell() -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(12.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(radius::INPUT))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::HAIRLINE)
}

fn row_side(bump: f32) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .h(px(20.0 + bump))
}

fn tool_icon_name(tool_key: &str) -> &'static str {
    let key = tool_key.to_ascii_lowercase();
    if key.contains("file") || key.contains("diff") || key.contains("patch") || key.contains("edit")
    {
        "file-code"
    } else if key.contains("command")
        || key.contains("shell")
        || key.contains("bash")
        || key.contains("exec")
        || key.contains("code")
        || key.contains("test")
    {
        "code-xml"
    } else {
        "wrench"
    }
}

/// `None` for success, which only earns a quiet check.
fn tool_outcome_pill(outcome: Option<i32>) -> Option<(&'static str, Tone)> {
    match outcome.and_then(|raw| v1::ToolOutcome::try_from(raw).ok()) {
        Some(v1::ToolOutcome::Succeeded) => None,
        Some(v1::ToolOutcome::Failed) => Some(("Failed", Tone::Danger)),
        Some(v1::ToolOutcome::Ambiguous) => Some(("Ambiguous", Tone::Warn)),
        Some(v1::ToolOutcome::Pending) | None => Some(("Pending", Tone::Info)),
    }
}

pub(crate) fn render_tool_item(tool: &v1::ToolSummary, time: &str, bump: f32) -> AnyElement {
    let outcome = match tool_outcome_pill(tool.outcome) {
        Some((label, tone)) => {
            components::state_pill(label, tone.fg(), tone.fill()).into_any_element()
        }
        None => components::icon("check", 14.0, theme::TERTIARY).into_any_element(),
    };
    let line_height = px(20.0 + bump);
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .overflow_hidden()
        .child(
            div()
                .flex_none()
                .h(line_height)
                .flex()
                .items_center()
                .child(components::icon(
                    tool_icon_name(&tool.tool_key),
                    14.0,
                    theme::TERTIARY,
                )),
        );
    if !tool.tool_key.is_empty() {
        left = left.child(
            components::mono(
                theme::size::MONO_LOG + bump,
                theme::MUTED,
                tool.tool_key.clone(),
            )
            .flex_none()
            .whitespace_nowrap()
            .line_height(line_height),
        );
    }
    if !tool.summary.is_empty() && tool.summary != tool.tool_key {
        left = left.child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::BODY,
                tool.summary.clone(),
            )
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .line_height(line_height),
        );
    }
    inset(
        row_shell().child(left).child(
            row_side(bump)
                .children(time_label(time, bump))
                .child(outcome),
        ),
    )
}

pub(crate) fn role_label(role: &str) -> &'static str {
    match role {
        "coordinator" | "root" => "Coordinator",
        "lead" => "Lead",
        "worker" | "build" | "builder" | "implementer" => "Builder",
        "reviewer" | "review" => "Reviewer",
        "watcher" => "Watcher",
        "tester" | "verify" => "Verify",
        _ => "Agent",
    }
}

/// Finished over required members of the newest batch this agent waits on; `None` when it owns no batch.
pub(crate) fn batch_progress(snapshot: &StoreSnapshot, agent_id: &str) -> Option<f32> {
    let wave = snapshot
        .waves
        .values()
        .filter(|w| w.parent_id == agent_id && w.required_count > 0)
        .max_by_key(|w| w.generation)?;
    Some((wave.finished_count as f32 / wave.required_count as f32).clamp(0.0, 1.0))
}

pub(crate) struct WorkerCard {
    pub(crate) id: SharedString,
    pub(crate) role_key: String,
    pub(crate) title: String,
    pub(crate) meta: String,
    pub(crate) state: Option<AgentState>,
    pub(crate) reconnecting: Option<Option<u32>>,
    pub(crate) selected: bool,
    pub(crate) progress: Option<f32>,
}

pub(crate) fn worker_card(card: WorkerCard, bump: f32) -> Stateful<Div> {
    let progress = card
        .progress
        .zip(card.state)
        .filter(|(_, state)| matches!(state, AgentState::Running | AgentState::Waiting));
    let base = components::card()
        .id(card.id)
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .gap(px(10.0))
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .w_full()
                .min_w_0()
                .gap(px(12.0))
                .child(components::role_tile(&card.role_key))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            components::title(theme::size::NODE_TITLE + bump, card.title)
                                .w_full()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            components::metadata(theme::size::CHROME_SMALL + bump, card.meta)
                                .w_full()
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .children(card.state.map(components::status_badge))
                .children(card.reconnecting.map(components::reconnecting_badge))
                .child(components::icon("chevron-right", 14.0, theme::TERTIARY)),
        )
        .children(
            progress.map(|(fraction, state)| components::progress_bar(fraction, state.color())),
        );
    if card.selected {
        base.bg(theme::TINT).border_color(theme::BORDER_PRIMARY)
    } else {
        base.hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
    }
}

pub(crate) fn render_spawn_item(
    session: &DesktopSession,
    notice: &v1::SpawnNotice,
    item_key: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let child_id = notice.child_agent_id.clone();
    let live_child = session.agent(&child_id);
    let title = if !notice.title.is_empty() {
        notice.title.clone()
    } else {
        live_child.map_or_else(|| child_id.clone(), |child| child.title.clone())
    };
    let role_key = if !notice.role_key.is_empty() {
        notice.role_key.as_str()
    } else {
        live_child.map_or("worker", |a| a.role_key.as_str())
    };
    let role = role_label(role_key);
    let card = WorkerCard {
        id: SharedString::from(format!("agent-chat-spawn-{item_key}-{child_id}")),
        role_key: role_key.to_owned(),
        title,
        meta: match live_child {
            Some(_) => format!(
                "{role} · {}",
                resolve_agent_route_view(&session.snapshot, &child_id).display_full
            ),
            None => role.to_owned(),
        },
        state: live_child.and_then(DesktopSession::agent_state),
        reconnecting: live_child.and_then(reconnecting_attempt),
        selected: false,
        progress: batch_progress(&session.snapshot, &child_id),
    };
    inset(
        worker_card(card, bump).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let _ = s.open_agent_inline_by_id(&child_id, cx);
        })),
    )
}

/// `Some(attempt)` while the reconnecting overlay decorates the agent's state.
pub(crate) fn reconnecting_attempt(agent: &v1::Agent) -> Option<Option<u32>> {
    let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting);
    theme::reconnecting_overlay(state, agent.overlay.as_ref())
        .map(|_| agent.overlay.as_ref().map(|o| o.attempt))
}

pub(crate) fn render_approval_item(
    session: &DesktopSession,
    notice: &v1::ApprovalNotice,
    time: &str,
    item_key: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let summary = if notice.summary.is_empty() {
        notice.request_id.clone()
    } else {
        notice.summary.clone()
    };
    let is_open = session
        .snapshot
        .requests
        .get(&notice.request_id)
        .is_some_and(|r| r.resolution.is_none());

    let mut side = row_side(bump).children(time_label(time, bump));
    if is_open {
        let req_id = notice.request_id.clone();
        side = side.child(
            components::secondary_button(
                SharedString::from(format!("agent-chat-approval-{item_key}")),
                "Review",
            )
            .h(px(24.0))
            .px(px(10.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.open_request(&req_id, cx))),
        );
    }
    let icon_color = if is_open {
        AgentState::NeedsYou.color()
    } else {
        theme::TERTIARY
    };
    inset(
        row_shell()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .overflow_hidden()
                    .child(components::icon("shield-check", 14.0, icon_color))
                    .child(
                        components::metadata(theme::size::NODE_TITLE + bump, "Approval")
                            .flex_none(),
                    )
                    .child(
                        components::text(theme::size::NODE_TITLE + bump, theme::BODY, summary)
                            .min_w_0()
                            .truncate(),
                    ),
            )
            .child(side),
    )
}

pub(crate) fn render_marker_item(notice: &v1::MarkerNotice, bump: f32) -> AnyElement {
    if akort_chat_ux::is_context_cleared_marker(notice) {
        return delivery::render_context_cleared_divider(notice).into_any_element();
    }
    let label = if notice.label.is_empty() {
        notice.marker_id.clone()
    } else {
        notice.label.clone()
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(12.0))
        .child(components::hairline_h().flex_1())
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, label)
                .min_w_0()
                .whitespace_normal(),
        )
        .child(components::hairline_h().flex_1())
        .into_any_element()
}

pub(crate) fn evidence_chip(label: impl Into<SharedString>, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .min_w_0()
        .max_w_full()
        .items_center()
        .gap(px(6.0))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::RAISED)
        .child(components::icon("clipboard-check", 12.0, theme::MUTED))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::BODY, label)
                .min_w_0()
                .truncate(),
        )
}

pub(crate) fn render_evidence_item(evidence_ref: &v1::Ref, time: &str, bump: f32) -> AnyElement {
    let label = match (evidence_ref.kind.as_str(), evidence_ref.id.as_str()) {
        ("" | "evidence", id) if !id.is_empty() => id.to_owned(),
        (kind, "") => kind.to_owned(),
        (kind, id) => format!("{kind} · {id}"),
    };
    inset(
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(evidence_chip(format!("Evidence · {label}"), bump))
            .children(time_label(time, bump)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unsuccessful_tools_earn_a_state_pill() {
        let label =
            |outcome: v1::ToolOutcome| tool_outcome_pill(Some(outcome as i32)).map(|(l, _)| l);
        assert_eq!(label(v1::ToolOutcome::Succeeded), None);
        assert_eq!(label(v1::ToolOutcome::Failed), Some("Failed"));
        assert_eq!(label(v1::ToolOutcome::Ambiguous), Some("Ambiguous"));
        assert_eq!(label(v1::ToolOutcome::Pending), Some("Pending"));
        assert_eq!(tool_outcome_pill(None).map(|(l, _)| l), Some("Pending"));
    }

    #[test]
    fn worker_progress_comes_only_from_a_real_batch() {
        let mut snapshot = StoreSnapshot::default();
        assert_eq!(batch_progress(&snapshot, "agent-a"), None);
        let wave = |generation, finished_count, required_count| v1::Wave {
            parent_id: "agent-a".to_owned(),
            generation,
            finished_count,
            required_count,
            ..Default::default()
        };
        let waves = Arc::make_mut(&mut snapshot.waves);
        waves.insert("w1".to_owned(), wave(1, 2, 2));
        waves.insert("w2".to_owned(), wave(2, 1, 4));
        assert_eq!(batch_progress(&snapshot, "agent-a"), Some(0.25));
        assert_eq!(batch_progress(&snapshot, "agent-b"), None);
    }
}
