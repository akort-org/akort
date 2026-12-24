//! When each thread last saw activity, for the palette's order: one pass over agents and thread summaries, kept per snapshot.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use akort_client::{StoreSnapshot, ThreadSummaries};

use crate::v1;
use akort_ui_session::mission_lookup::MissionLookup;

/// Seconds, nanos and mission revision; later sorts first in the palette.
pub(super) type Recency = (i64, i32, u64);

type Stamp = (i64, i32);

fn note<'a>(latest: &mut HashMap<&'a str, Stamp>, key: &'a str, at: Option<Stamp>) {
    if let Some(at) = at {
        let best = latest.entry(key).or_default();
        *best = (*best).max(at);
    }
}

fn thread_recency(snapshot: &StoreSnapshot) -> HashMap<String, Recency> {
    #[cfg(test)]
    PASSES.with(|passes| passes.set(passes.get() + 1));
    let mut missions = MissionLookup::new(snapshot);
    let mut latest: HashMap<&str, Stamp> = HashMap::new();
    for (agent_id, agent) in snapshot.agents.iter() {
        let summary = snapshot.thread_summaries.get(&agent.thread_id);
        if let Some(at) = summary.and_then(|summary| summary.latest_at())
            && let Some(mission) = missions.mission_of(agent_id)
        {
            note(&mut latest, mission, Some((at.seconds, at.nanos)));
        }
    }
    for event in snapshot.route_events.values() {
        if let Some(mission) = missions.mission_of(&event.agent_id) {
            note(
                &mut latest,
                mission,
                event.occurred_at.map(|t| (t.seconds, t.nanos)),
            );
        }
    }
    for request in snapshot.requests.values() {
        let named = request.source_mission_id.as_deref();
        let mission = named
            .filter(|id| !id.is_empty())
            .or_else(|| missions.mission_of(&request.source_id));
        if let Some(mission) = mission {
            note(
                &mut latest,
                mission,
                request.created_at.map(|t| (t.seconds, t.nanos)),
            );
        }
    }

    snapshot
        .missions
        .iter()
        .map(|(id, mission)| {
            note(
                &mut latest,
                id,
                mission.stale_since.map(|t| (t.seconds, t.nanos)),
            );
            let (seconds, nanos) = latest.get(id.as_str()).copied().unwrap_or_default();
            let revision = mission.r#ref.as_ref().map_or(0, |r| r.revision);
            (id.clone(), (seconds, nanos, revision))
        })
        .collect()
}

/// Weak, so a closed palette keeps no old rows; a live `Weak` also keeps an address from being reused.
struct Sources {
    missions: Weak<BTreeMap<String, v1::Mission>>,
    agents: Weak<BTreeMap<String, v1::Agent>>,
    thread_summaries: Weak<ThreadSummaries>,
    route_events: Weak<BTreeMap<String, v1::RouteEvent>>,
    requests: Weak<BTreeMap<String, v1::OwnerRequest>>,
}

fn is_same<T>(held: &Weak<T>, current: &Arc<T>) -> bool {
    std::ptr::eq(held.as_ptr(), Arc::as_ptr(current))
}

impl Sources {
    fn of(snapshot: &StoreSnapshot) -> Self {
        Self {
            missions: Arc::downgrade(&snapshot.missions),
            agents: Arc::downgrade(&snapshot.agents),
            thread_summaries: Arc::downgrade(&snapshot.thread_summaries),
            route_events: Arc::downgrade(&snapshot.route_events),
            requests: Arc::downgrade(&snapshot.requests),
        }
    }

    fn are_current(&self, snapshot: &StoreSnapshot) -> bool {
        is_same(&self.missions, &snapshot.missions)
            && is_same(&self.agents, &snapshot.agents)
            && is_same(&self.thread_summaries, &snapshot.thread_summaries)
            && is_same(&self.route_events, &snapshot.route_events)
            && is_same(&self.requests, &snapshot.requests)
    }
}

type Cached = Option<(Sources, Rc<HashMap<String, Recency>>)>;

thread_local! {
    static CACHE: RefCell<Cached> = const { RefCell::new(None) };
    #[cfg(test)]
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Recency of every mission, computed again only when something it is built from changed.
pub(super) fn cached_thread_recency(snapshot: &StoreSnapshot) -> Rc<HashMap<String, Recency>> {
    CACHE.with_borrow_mut(|cache| {
        if let Some((sources, recency)) = cache
            && sources.are_current(snapshot)
        {
            return Rc::clone(recency);
        }
        let recency = Rc::new(thread_recency(snapshot));
        *cache = Some((Sources::of(snapshot), Rc::clone(&recency)));
        recency
    })
}

#[cfg(test)]
#[path = "thread_recency_tests.rs"]
mod tests;
