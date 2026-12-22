//! Chronological ordering of transcript items and handoffs.

use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CoordinatorTimelineEntry {
    Transcript {
        key: String,
        ts: (i64, i32),
        ordinal: u64,
    },
    FallbackHandoff {
        agent_id: String,
        key: String,
        notice: Box<v1::HandoffNotice>,
        occurred_at: Option<(i64, i32)>,
        ts: (i64, i32),
        pin_generation: u64,
    },
}

impl CoordinatorTimelineEntry {
    fn sort_key(&self) -> ((i64, i32), u8, u64, &str) {
        match self {
            Self::Transcript { key, ts, ordinal } => (*ts, 0, *ordinal, key.as_str()),
            Self::FallbackHandoff {
                key,
                ts,
                pin_generation,
                ..
            } => (*ts, 1, *pin_generation, key.as_str()),
        }
    }
}

/// Latest route switch by an agent of the thread that `root_id` coordinates.
fn latest_fallback_route_event_entry(
    snapshot: &StoreSnapshot,
    root_id: &str,
) -> Option<CoordinatorTimelineEntry> {
    let mission = snapshot.agent_mission(root_id);
    let event = snapshot
        .route_events
        .values()
        .filter(|e| snapshot.agent_mission(&e.agent_id) == mission)
        .filter(|e| e.from_route.is_some() || !e.from_account_key.is_empty())
        .max_by_key(|e| {
            (
                e.occurred_at
                    .as_ref()
                    .map_or((0i64, 0i32), |t| (t.seconds, t.nanos)),
                e.pin_generation,
            )
        })?;
    let reason = match event
        .kind
        .and_then(|raw| v1::RouteEventKind::try_from(raw).ok())
    {
        Some(v1::RouteEventKind::Rollover) => v1::HandoffReason::Quota,
        Some(v1::RouteEventKind::Failback) => v1::HandoffReason::Failback,
        _ => v1::HandoffReason::Manual,
    };
    let same_route = event.from_route == event.to_route;
    let cache_impact = if same_route {
        v1::CacheImpact::Partial
    } else {
        v1::CacheImpact::Cold
    };
    let notice = v1::HandoffNotice {
        from_route: event.from_route.clone(),
        to_route: event.to_route.clone(),
        reason: Some(reason as i32),
        summary_stats: None,
        cache_impact: Some(cache_impact as i32),
        from_account_key: event.from_account_key.clone(),
        to_account_key: event.to_account_key.clone(),
        context_policy: Some(if same_route {
            v1::ContextPolicy::Keep as i32
        } else {
            v1::ContextPolicy::Compact as i32
        }),
        pin_generation: event.pin_generation,
        artifact_ref: None,
    };
    let occurred_at = event.occurred_at.as_ref().map(|t| (t.seconds, t.nanos));
    let agent_id = if event.agent_id.is_empty() {
        root_id.to_owned()
    } else {
        event.agent_id.clone()
    };
    let key = event
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("coord-route-event")
        .to_owned();
    Some(CoordinatorTimelineEntry::FallbackHandoff {
        agent_id,
        key,
        notice: Box::new(notice),
        occurred_at,
        ts: occurred_at.unwrap_or((i64::MAX, 0)),
        pin_generation: event.pin_generation,
    })
}

pub(super) fn ordered_coordinator_timeline(
    snapshot: &StoreSnapshot,
    root_id: &str,
    item_keys: &[String],
    include_fallback_handoff: bool,
) -> Vec<CoordinatorTimelineEntry> {
    let mut entries = Vec::with_capacity(item_keys.len() + 1);
    let mut has_transcript_handoff = false;
    for key in item_keys {
        let Some(item) = snapshot.transcript.get(key) else {
            continue;
        };
        has_transcript_handoff |= matches!(item.body, Some(v1::transcript_item::Body::Handoff(_)));
        let ts = item
            .occurred_at
            .as_ref()
            .map_or((i64::MAX, 0), |t| (t.seconds, t.nanos));
        entries.push(CoordinatorTimelineEntry::Transcript {
            key: key.clone(),
            ts,
            ordinal: item.ordinal,
        });
    }
    if include_fallback_handoff
        && !has_transcript_handoff
        && let Some(fallback) = latest_fallback_route_event_entry(snapshot, root_id)
    {
        entries.push(fallback);
    }
    entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    entries
}

pub(super) fn render_latest_handoff_divider(
    session: &DesktopSession,
    root_id: &str,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if let Some((key, item, notice)) = session
        .snapshot
        .transcript
        .iter()
        .filter(|(_, item)| item.thread_id == thread_id)
        .filter_map(|(k, item)| match &item.body {
            Some(v1::transcript_item::Body::Handoff(notice)) => Some((k, item, notice)),
            _ => None,
        })
        .max_by_key(|(_, item, _)| {
            (
                item.occurred_at
                    .as_ref()
                    .map_or((0i64, 0i32), |t| (t.seconds, t.nanos)),
                item.ordinal,
            )
        })
    {
        let time =
            agent_chat::format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)));
        let item_key = item
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str());
        return Some(agent_chat::render_handoff_divider_concise(
            session, root_id, item_key, notice, &time, bump, cx,
        ));
    }

    let entry = latest_fallback_route_event_entry(&session.snapshot, root_id)?;
    render_fallback_handoff(session, &entry, bump, cx)
}

/// `None` for a transcript entry, which renders through its own row.
pub(super) fn render_fallback_handoff(
    session: &DesktopSession,
    entry: &CoordinatorTimelineEntry,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let CoordinatorTimelineEntry::FallbackHandoff {
        agent_id,
        key,
        notice,
        occurred_at,
        ..
    } = entry
    else {
        return None;
    };
    let time = agent_chat::format_timestamp(*occurred_at);
    Some(agent_chat::render_handoff_divider_concise(
        session, agent_id, key, notice, &time, bump, cx,
    ))
}
