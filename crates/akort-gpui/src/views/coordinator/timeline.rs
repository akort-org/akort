//! The latest route switch among a conversation's agents; it shows while no message records a handoff.

use super::*;
use crate::views::chat_view::RouteSwitch;

/// A route switch as its event records it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct UnrecordedSwitch {
    agent_id: String,
    notice: v1::HandoffNotice,
    /// Its row in the conversation.
    pub(super) row: RouteSwitch,
}

/// The maps an answer was read from; holding them keeps their addresses from being reused.
struct Sources {
    root_id: String,
    missions: Arc<BTreeMap<String, v1::Mission>>,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    route_events: Arc<BTreeMap<String, v1::RouteEvent>>,
}

impl Sources {
    fn of(snapshot: &StoreSnapshot, root_id: &str) -> Self {
        Self {
            root_id: root_id.to_owned(),
            missions: Arc::clone(&snapshot.missions),
            agents: Arc::clone(&snapshot.agents),
            route_events: Arc::clone(&snapshot.route_events),
        }
    }

    fn is_same(&self, snapshot: &StoreSnapshot, root_id: &str) -> bool {
        self.root_id == root_id
            && Arc::ptr_eq(&self.missions, &snapshot.missions)
            && Arc::ptr_eq(&self.agents, &snapshot.agents)
            && Arc::ptr_eq(&self.route_events, &snapshot.route_events)
    }
}

/// The answer for the conversation on screen.
#[derive(Default)]
struct LatestSwitch(Option<(Sources, Option<Arc<UnrecordedSwitch>>)>);

impl Global for LatestSwitch {}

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

impl UnrecordedSwitch {
    /// Reads every route event only when one of them, an agent or a mission changed.
    pub(super) fn latest(
        snapshot: &StoreSnapshot,
        root_id: &str,
        cx: &mut App,
    ) -> Option<Arc<Self>> {
        let cache = cx.default_global::<LatestSwitch>();
        if let Some((sources, switch)) = &cache.0
            && sources.is_same(snapshot, root_id)
        {
            return switch.clone();
        }
        let switch = Self::find(snapshot, root_id).map(Arc::new);
        cache.0 = Some((Sources::of(snapshot, root_id), switch.clone()));
        switch
    }

    /// Latest route switch by an agent of the thread that `root_id` coordinates.
    pub(super) fn find(snapshot: &StoreSnapshot, root_id: &str) -> Option<Self> {
        let mission = snapshot.agent_mission(root_id)?;
        let mut in_thread: HashMap<&str, bool> = HashMap::new();
        let event = snapshot
            .route_events
            .values()
            .filter(|e| e.from_route.is_some() || !e.from_account_key.is_empty())
            .filter(|e| e.to_route.is_some() || !e.to_account_key.is_empty())
            .filter(|e| {
                *in_thread.entry(e.agent_id.as_str()).or_insert_with(|| {
                    snapshot.agent_mission(&e.agent_id).as_ref() == Some(&mission)
                })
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
        Some(Self {
            agent_id: event.agent_id.clone(),
            notice: v1::HandoffNotice {
                from_route: event.from_route.clone(),
                to_route: event.to_route.clone(),
                reason: recorded_reason(event).map(|reason| reason as i32),
                from_account_key: event.from_account_key.clone(),
                to_account_key: event.to_account_key.clone(),
                pin_generation: event.pin_generation,
                ..Default::default()
            },
            row: RouteSwitch {
                key: key.into(),
                occurred_at: event.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)),
            },
        })
    }

    pub(super) fn render(
        &self,
        session: &DesktopSession,
        bump: f32,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let time = agent_chat::format_timestamp(self.row.occurred_at);
        agent_chat::render_handoff_divider_concise(
            session,
            &self.agent_id,
            &self.row.key,
            &self.notice,
            &time,
            bump,
            cx,
        )
    }
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
