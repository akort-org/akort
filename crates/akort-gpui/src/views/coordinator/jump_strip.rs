//! Slim state and jump-filter strip above the conversation.

use super::*;

pub(super) fn render_jump_strip(
    session: &DesktopSession,
    layout: &LayoutRects,
    root_agent: Option<&v1::Agent>,
    active_filter: JumpFilter,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let state = root_agent.and_then(DesktopSession::agent_state);
    let wire_overlay = root_agent
        .zip(state)
        .and_then(|(a, state)| theme::reconnecting_overlay(state, a.overlay.as_ref()));
    let conn_attempt = match session.snapshot.connection {
        akort_client::ConnectionState::Reconnecting { attempt }
            if state.is_some_and(AgentState::accepts_reconnecting) =>
        {
            Some(attempt)
        }
        _ => None,
    };
    let show_reconnecting = wire_overlay.is_some() || conn_attempt.is_some();
    let reconnect_attempt = root_agent
        .and_then(|a| a.overlay.as_ref())
        .map(|o| o.attempt)
        .or(conn_attempt);

    let left = div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(8.0))
        .child(
            div()
                .flex_none()
                .size(px(6.0))
                .rounded_full()
                .bg(state.map_or(theme::TERTIARY, AgentState::color)),
        )
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                state.map_or_else(
                    || "Coordinator".to_owned(),
                    |state| format!("Coordinator · {}", state.label()),
                ),
            )
            .min_w_0()
            .truncate(),
        )
        .children(show_reconnecting.then(|| components::reconnecting_badge(reconnect_attempt)));

    let filters = [
        ("jump-decisions", "Decisions", JumpFilter::Decisions),
        ("jump-errors", "Errors", JumpFilter::Errors),
        ("jump-latest", "Latest", JumpFilter::Latest),
    ];
    let right = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(2.0))
        .children(filters.into_iter().map(|(id, label, filter)| {
            let active = active_filter == filter;
            let ui_clone = ui.cloned();
            let button = div()
                .id(id)
                .debug_selector(|| id.to_owned())
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(theme::radius::BTN))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .cursor_pointer()
                .child(label)
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(ui_entity) = &ui_clone {
                        ui_entity.update(cx, |s, cx| {
                            s.jump_filter = filter;
                            cx.notify();
                        });
                    }
                }));
            if active {
                button.bg(theme::RAISED).text_color(theme::BODY)
            } else {
                button
                    .text_color(theme::TERTIARY)
                    .hover(|s| s.text_color(theme::INK))
            }
        }));

    let frame = layout.coordinator;
    let column = layout.reading_column;
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .size_full()
        .gap(px(12.0))
        .pl(px((column.x - frame.x).max(0.0) + READING_PAD))
        .pr(px((frame.right() - column.right()).max(0.0) + READING_PAD))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(right)
        .into_any_element()
}
