//! Worker cards inside the Coordinator conversation.

use super::*;

pub(super) fn timeline_spawn_agent_ids(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut spawns: Vec<(u64, &str)> = snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id && item.wave_id == WAVE_03)
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Spawn(notice)) => {
                Some((item.ordinal, notice.child_agent_id.as_str()))
            }
            _ => None,
        })
        .collect();
    spawns.sort_by_key(|(ordinal, _)| *ordinal);

    for (_, child_id) in spawns {
        if snapshot.agents.contains_key(child_id) && !ids.iter().any(|id| id == child_id) {
            ids.push(child_id.to_owned());
        }
    }
    if ids.is_empty() {
        for fallback in [
            AGENT_LOCATION_STREAM,
            AGENT_MAP_VIEW,
            AGENT_EVENTS,
            AGENT_ROUTE_REPLAY,
        ] {
            if snapshot.agents.contains_key(fallback) && !ids.iter().any(|id| id == fallback) {
                ids.push(fallback.to_owned());
            }
        }
    } else if snapshot.agents.contains_key(AGENT_LOCATION_STREAM)
        && !ids.iter().any(|id| id == AGENT_LOCATION_STREAM)
    {
        ids.insert(0, AGENT_LOCATION_STREAM.to_owned());
    }
    ids.truncate(4);
    ids
}

pub(super) fn render_spawn_card(
    session: &DesktopSession,
    agent_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let agent = session.agent(agent_id)?;
    let route_view = resolve_agent_route_view(&session.snapshot, agent_id);
    let card = rows::WorkerCard {
        id: SharedString::from(format!("spawn-card-{agent_id}")),
        role_key: agent.role_key.clone(),
        title: agent.title.clone(),
        meta: format!(
            "{} · {}",
            rows::role_label(&agent.role_key),
            route_view.display_full
        ),
        state: Some(DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting)),
        reconnecting: rows::reconnecting_attempt(agent),
        selected: session.selected_agent_id.as_deref() == Some(agent_id),
        progress: rows::batch_progress(&session.snapshot, agent_id),
    };
    let target_id = agent_id.to_owned();
    Some(
        rows::worker_card(card, bump)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.open_agent_inline_by_id(&target_id, cx);
            }))
            .into_any_element(),
    )
}
