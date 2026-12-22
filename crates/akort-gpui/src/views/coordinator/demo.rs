//! Scripted conversation of the seeded Atlas demo thread; every other thread renders `live`.

use akort_client::shadow::atlas::{
    AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, AGENT_ROUTE_REPLAY, MISSION_LIVE,
    THREAD_COORDINATOR, WAVE_01, WAVE_02, WAVE_03,
};

use super::transcript_row::{CitationJump, ThreadScope, item_time, render_transcript_row};
use super::*;

/// The one gate for demo copy: a shadow session showing the seeded Atlas coordinator thread.
pub(super) fn is_demo_thread(session: &DesktopSession, thread_id: &str) -> bool {
    session.is_shadow()
        && session.active_mission_id == MISSION_LIVE
        && thread_id == THREAD_COORDINATOR
}

fn timeline_spawn_agent_ids(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<String> {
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

/// The seeded summary turn, rewritten in product language.
fn summary_turn(
    item: &v1::TranscriptItem,
    done: u64,
    required: u64,
    bump: f32,
) -> Option<AnyElement> {
    let Some(v1::transcript_item::Body::Text(seg)) = &item.body else {
        return None;
    };
    if !seg.text.starts_with("Wave 03 · Live updates") {
        return None;
    }
    let time = item_time(item);
    let evidence = div()
        .flex()
        .pt(px(6.0))
        .child(rows::evidence_chip("Replay evidence · 8 cases", bump));
    Some(message::render_plain_turn(
        &AuthorIdentity::Coordinator("Coordinator"),
        if time.is_empty() { "10:47" } else { &time },
        &format!(
            "Batch 3 · {}. Map view handed off cleanly to North; Location stream is waiting on the refresh cadence.",
            batch_progress_label(done, required)
        ),
        Some(evidence.into_any_element()),
        bump,
    ))
}

pub(super) fn render_demo_rows(
    scope: ThreadScope<'_>,
    item_keys: &[String],
    jump_filter: JumpFilter,
    expanded_waves: &HashSet<String>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let mut out = Vec::new();
    if jump_filter != JumpFilter::Errors {
        let folded = [
            (WAVE_01, "Batch 1 · Location events · 38 turns", "3/3 done"),
            (WAVE_02, "Batch 2 · Map prototype · 62 turns", "4/4 done"),
        ]
        .map(|(wave_id, title, status)| {
            render_folded_wave(
                session,
                thread_id,
                wave_id,
                title,
                status,
                expanded_waves.contains(wave_id),
                ui,
                bump,
                cx,
            )
        });
        out.push(
            div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap(px(GROUP_GAP))
                .debug_selector(|| "conversation-demo".to_owned())
                .children(folded)
                .into_any_element(),
        );
    }

    let (done, required) = session
        .snapshot
        .waves
        .get(WAVE_03)
        .map_or((4, 6), |w| (w.finished_count, w.required_count));
    out.push(render_batch_divider(
        "Batch 3 · Live updates",
        Some(batch_progress_label(done, required)),
        bump,
    ));

    if jump_filter == JumpFilter::Errors {
        out.push(
            render_latest_handoff_divider(session, root_id, thread_id, bump, cx).unwrap_or_else(
                || {
                    components::metadata(theme::size::CHROME + bump, NO_ERRORS_COPY)
                        .into_any_element()
                },
            ),
        );
        return out;
    }

    out.push(message::render_plain_turn(
        &AuthorIdentity::Owner,
        "10:23",
        "Ship live courier tracking on iOS and Android without breaking offline replay. Keep the map responsive when pings spike.",
        None,
        bump,
    ));
    out.push(message::render_plain_turn(
        &AuthorIdentity::Coordinator("Coordinator"),
        "10:24",
        "Splitting into Batch 3: Location stream, Map view, Client, Events, and Replay tests. I'll wait for all leads to report back and flag any API contract questions.",
        None,
        bump,
    ));

    if jump_filter != JumpFilter::Decisions {
        let cards: Vec<AnyElement> = timeline_spawn_agent_ids(&session.snapshot, thread_id)
            .iter()
            .map(|agent_id| render_spawn_card(session, agent_id, None, bump, cx))
            .collect();
        if !cards.is_empty() {
            out.push(render_worker_group(cards, true));
        }
    }

    let batch_keys: Vec<String> = item_keys
        .iter()
        .filter(|key| {
            session
                .snapshot
                .transcript
                .get(*key)
                .is_some_and(|item| item.wave_id != WAVE_01 && item.wave_id != WAVE_02)
        })
        .cloned()
        .collect();
    let mut jump = CitationJump::take(thread_id, cx);
    let timeline = ordered_coordinator_timeline(
        &session.snapshot,
        root_id,
        &batch_keys,
        jump_filter != JumpFilter::Decisions,
    );
    for (idx, entry) in timeline.iter().enumerate() {
        match entry {
            CoordinatorTimelineEntry::Transcript { key, .. } => {
                let summary = session
                    .snapshot
                    .transcript
                    .get(key)
                    .and_then(|item| summary_turn(item, done, required, bump));
                out.extend(render_transcript_row(
                    scope, key, idx, summary, &mut jump, cx,
                ));
            }
            CoordinatorTimelineEntry::FallbackHandoff { .. } => {
                out.extend(render_fallback_handoff(session, entry, bump, cx));
            }
        }
    }
    jump.finish(thread_id, cx);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_cards_render_once_in_timeline_order_with_no_leading_strip() {
        let mut snapshot = StoreSnapshot::default();
        let agents = std::sync::Arc::make_mut(&mut snapshot.agents);
        for (id, title) in [
            (AGENT_LOCATION_STREAM, "Location stream"),
            (AGENT_MAP_VIEW, "Map view"),
            (AGENT_EVENTS, "Events"),
        ] {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    title: title.to_owned(),
                    ..Default::default()
                },
            );
        }

        let transcript = std::sync::Arc::make_mut(&mut snapshot.transcript);
        let spawns = [
            ("item-3", 30_u64, AGENT_EVENTS),
            ("item-1", 10_u64, AGENT_LOCATION_STREAM),
            ("item-2", 20_u64, AGENT_MAP_VIEW),
            ("item-dup", 25_u64, AGENT_MAP_VIEW),
        ];
        for (item_id, ordinal, child_id) in spawns {
            transcript.insert(
                item_id.to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-coord".to_owned(),
                    wave_id: WAVE_03.to_owned(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Spawn(v1::SpawnNotice {
                        child_agent_id: child_id.to_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }

        let ordered = timeline_spawn_agent_ids(&snapshot, "thread-coord");
        assert_eq!(
            ordered,
            vec![
                AGENT_LOCATION_STREAM.to_owned(),
                AGENT_MAP_VIEW.to_owned(),
                AGENT_EVENTS.to_owned(),
            ]
        );
    }
}
