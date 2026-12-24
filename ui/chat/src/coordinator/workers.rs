//! Worker cards inside the Coordinator conversation.

use super::*;

/// `notice` names a worker whose agent row is not in the snapshot.
pub(super) fn render_spawn_card(
    session: &DesktopSession,
    agent_id: &str,
    notice: Option<&v1::SpawnNotice>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let agent = session.agent(agent_id);
    let role_key = agent
        .map(|a| a.role_key.as_str())
        .or_else(|| notice.map(|n| n.role_key.as_str()))
        .unwrap_or_default();
    let title = agent
        .map(|a| a.title.as_str())
        .or_else(|| notice.map(|n| n.title.as_str()))
        .filter(|title| !title.is_empty())
        .unwrap_or(agent_id);
    let role = rows::role_label(role_key);
    let card = rows::WorkerCard {
        id: SharedString::from(format!("spawn-card-{agent_id}")),
        role_key: role_key.to_owned(),
        title: title.to_owned(),
        meta: match agent {
            Some(_) => format!(
                "{role} · {}",
                resolve_agent_route_view(&session.snapshot, agent_id).display_full
            ),
            None => role.to_owned(),
        },
        state: agent.and_then(DesktopSession::agent_state),
        reconnecting: agent.and_then(rows::reconnecting_attempt),
        selected: session.selected_agent_id.as_deref() == Some(agent_id),
        progress: rows::batch_progress(&session.snapshot, agent_id),
    };
    let target_id = agent_id.to_owned();
    rows::worker_card(card, bump)
        .debug_selector(|| format!("spawn-card-{agent_id}"))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.open_agent_inline_by_id(&target_id, cx);
        }))
        .into_any_element()
}

/// Cards sit closer to the row they follow than two turns do.
pub(super) fn render_worker_group(cards: Vec<AnyElement>, follows_row: bool) -> AnyElement {
    let mut group = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(GROUP_GAP));
    if follows_row {
        group = group.mt(px(CARDS_AFTER_TURN - TURN_GAP));
    }
    message::inset(group.children(cards))
}
