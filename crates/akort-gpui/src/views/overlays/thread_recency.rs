//! When each thread last saw activity, for the palette's order: one pass over agents and rows, kept per snapshot.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use akort_client::StoreSnapshot;

use crate::v1;

/// Seconds, nanos and mission revision; later sorts first in the palette.
pub(super) type Recency = (i64, i32, u64);

type Stamp = (i64, i32);

/// Finds an agent's mission like `StoreSnapshot::agent_mission`, walking each parent link once.
struct MissionLookup<'a> {
    snapshot: &'a StoreSnapshot,
    by_root: HashMap<&'a str, &'a str>,
    known: HashMap<&'a str, Option<&'a str>>,
}

impl<'a> MissionLookup<'a> {
    fn new(snapshot: &'a StoreSnapshot) -> Self {
        let mut by_root = HashMap::new();
        for (id, mission) in snapshot.missions.iter() {
            by_root
                .entry(mission.root_id.as_str())
                .or_insert(id.as_str());
        }
        Self {
            snapshot,
            by_root,
            known: HashMap::new(),
        }
    }

    fn mission_of(&mut self, agent_id: &'a str) -> Option<&'a str> {
        let mut path = Vec::new();
        let mut on_path = HashSet::new();
        let mut cursor = agent_id;
        let mission = loop {
            if let Some(known) = self.known.get(cursor) {
                break *known;
            }
            if !on_path.insert(cursor) {
                break None;
            }
            path.push(cursor);
            let Some(agent) = self.snapshot.agents.get(cursor) else {
                break None;
            };
            match agent.parent_id.as_deref().filter(|id| !id.is_empty()) {
                Some(parent) => cursor = parent,
                None => break self.by_root.get(cursor).copied(),
            }
        };
        self.known.extend(path.into_iter().map(|id| (id, mission)));
        mission
    }
}

fn note<'a>(latest: &mut HashMap<&'a str, Stamp>, key: &'a str, at: Option<Stamp>) {
    if let Some(at) = at {
        let best = latest.entry(key).or_default();
        *best = (*best).max(at);
    }
}

fn thread_recency(snapshot: &StoreSnapshot) -> HashMap<String, Recency> {
    #[cfg(test)]
    PASSES.with(|passes| passes.set(passes.get() + 1));
    let mut by_thread: HashMap<&str, Stamp> = HashMap::new();
    for item in snapshot.transcript.values() {
        note(
            &mut by_thread,
            &item.thread_id,
            item.occurred_at.map(|t| (t.seconds, t.nanos)),
        );
    }

    let mut missions = MissionLookup::new(snapshot);
    let mut latest: HashMap<&str, Stamp> = HashMap::new();
    for (agent_id, agent) in snapshot.agents.iter() {
        if let Some(stamp) = by_thread.get(agent.thread_id.as_str())
            && let Some(mission) = missions.mission_of(agent_id)
        {
            note(&mut latest, mission, Some(*stamp));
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
    transcript: Weak<BTreeMap<String, v1::TranscriptItem>>,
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
            transcript: Arc::downgrade(&snapshot.transcript),
            route_events: Arc::downgrade(&snapshot.route_events),
            requests: Arc::downgrade(&snapshot.requests),
        }
    }

    fn are_current(&self, snapshot: &StoreSnapshot) -> bool {
        is_same(&self.missions, &snapshot.missions)
            && is_same(&self.agents, &snapshot.agents)
            && is_same(&self.transcript, &snapshot.transcript)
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
