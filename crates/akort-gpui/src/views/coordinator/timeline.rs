//! Canonical ordering of transcript items and the route event shown among them.

use super::*;

type Timestamp = (i64, i32);

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CoordinatorTimelineEntry {
    Transcript {
        key: String,
    },
    /// A route switch that no transcript handoff records.
    FallbackHandoff {
        agent_id: String,
        key: String,
        notice: Box<v1::HandoffNotice>,
        occurred_at: Option<Timestamp>,
    },
}

#[cfg(test)]
thread_local! {
    /// Transcript rows looked up while ordering and indexing a conversation.
    pub(super) static ITEM_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn transcript_item<'a>(
    snapshot: &'a StoreSnapshot,
    key: &str,
) -> Option<&'a v1::TranscriptItem> {
    #[cfg(test)]
    {
        ITEM_LOOKUPS.with(|count| count.set(count.get() + 1));
        crate::views::scale_counters::visited(
            crate::views::scale_counters::Surface::Coordinator,
            1,
        );
    }
    snapshot.transcript.get(key)
}

fn item_ts(item: &v1::TranscriptItem) -> Option<Timestamp> {
    item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos))
}

/// The reason the event itself records; a rollover without a known cause has none.
fn recorded_reason(event: &v1::RouteEvent) -> Option<v1::HandoffReason> {
    let kind = event
        .kind
        .and_then(|raw| v1::RouteEventKind::try_from(raw).ok());
    let cause = event
        .cause
        .and_then(|raw| v1::ErrorClass::try_from(raw).ok());
    match (kind, cause) {
        (Some(v1::RouteEventKind::ManualSwitch), _) => Some(v1::HandoffReason::Manual),
        (Some(v1::RouteEventKind::Failback), _) => Some(v1::HandoffReason::Failback),
        (_, Some(v1::ErrorClass::MacroQuotaExhausted)) => Some(v1::HandoffReason::Quota),
        (_, Some(v1::ErrorClass::ProviderOutage)) => Some(v1::HandoffReason::Outage),
        _ => None,
    }
}

/// Latest route switch by an agent of the thread that `root_id` coordinates.
fn latest_fallback_route_event_entry(
    snapshot: &StoreSnapshot,
    root_id: &str,
) -> Option<CoordinatorTimelineEntry> {
    let mission = snapshot.agent_mission(root_id)?;
    let mut in_thread: HashMap<&str, bool> = HashMap::new();
    let event = snapshot
        .route_events
        .values()
        .filter(|e| e.from_route.is_some() || !e.from_account_key.is_empty())
        .filter(|e| e.to_route.is_some() || !e.to_account_key.is_empty())
        .filter(|e| {
            *in_thread
                .entry(e.agent_id.as_str())
                .or_insert_with(|| snapshot.agent_mission(&e.agent_id).as_ref() == Some(&mission))
        })
        .max_by_key(|e| {
            (
                e.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)),
                e.pin_generation,
            )
        })?;
    let key = event
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("coord-route-event")
        .to_owned();
    Some(CoordinatorTimelineEntry::FallbackHandoff {
        agent_id: event.agent_id.clone(),
        key,
        notice: Box::new(v1::HandoffNotice {
            from_route: event.from_route.clone(),
            to_route: event.to_route.clone(),
            reason: recorded_reason(event).map(|reason| reason as i32),
            from_account_key: event.from_account_key.clone(),
            to_account_key: event.to_account_key.clone(),
            pin_generation: event.pin_generation,
            ..Default::default()
        }),
        occurred_at: event.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)),
    })
}

/// Where an event without an ordinal belongs among ordinal-ordered items; an undated one goes last.
fn insertion_index(items: &[&v1::TranscriptItem], at: Option<Timestamp>) -> usize {
    let Some(at) = at else {
        return items.len();
    };
    let dated = |wanted: &dyn Fn(Timestamp) -> bool, item: &&v1::TranscriptItem| {
        item_ts(item).is_some_and(wanted)
    };
    items
        .iter()
        .rposition(|item| dated(&|ts| ts <= at, item))
        .map(|ix| ix + 1)
        .or_else(|| items.iter().position(|item| dated(&|ts| ts > at, item)))
        .unwrap_or(items.len())
}

/// Items in canonical ordinal order; timestamps only place the route event, since imported rows may lack them.
pub(super) fn ordered_coordinator_timeline(
    snapshot: &StoreSnapshot,
    root_id: &str,
    item_keys: &[String],
    include_fallback_handoff: bool,
) -> Vec<CoordinatorTimelineEntry> {
    let mut rows: Vec<(&String, &v1::TranscriptItem)> = item_keys
        .iter()
        .filter_map(|key| Some((key, transcript_item(snapshot, key)?)))
        .collect();
    rows.sort_by(|(a_key, a), (b_key, b)| {
        (a.ordinal, item_ts(a), a_key).cmp(&(b.ordinal, item_ts(b), b_key))
    });
    let (keys, items): (Vec<&String>, Vec<&v1::TranscriptItem>) = rows.into_iter().unzip();
    let mut entries: Vec<CoordinatorTimelineEntry> = keys
        .into_iter()
        .map(|key| CoordinatorTimelineEntry::Transcript { key: key.clone() })
        .collect();
    let has_transcript_handoff = items
        .iter()
        .any(|item| matches!(item.body, Some(v1::transcript_item::Body::Handoff(_))));
    if include_fallback_handoff
        && !has_transcript_handoff
        && let Some(fallback) = latest_fallback_route_event_entry(snapshot, root_id)
    {
        let at = match &fallback {
            CoordinatorTimelineEntry::FallbackHandoff { occurred_at, .. } => *occurred_at,
            CoordinatorTimelineEntry::Transcript { .. } => None,
        };
        entries.insert(insertion_index(&items, at), fallback);
    }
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
        .max_by_key(|(_, item, _)| (item.ordinal, item_ts(item)))
    {
        let time = agent_chat::format_timestamp(item_ts(item));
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
