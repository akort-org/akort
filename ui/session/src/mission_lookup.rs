//! Which mission each agent belongs to, for callers that ask about many agents of one snapshot.

use std::collections::{HashMap, HashSet};

use akort_client::StoreSnapshot;

/// Finds an agent's mission like `StoreSnapshot::agent_mission`, walking each parent link once.
#[doc(hidden)]
pub struct MissionLookup<'a> {
    snapshot: &'a StoreSnapshot,
    by_root: HashMap<&'a str, &'a str>,
    known: HashMap<&'a str, Option<&'a str>>,
}

impl<'a> MissionLookup<'a> {
    #[doc(hidden)]
    pub fn new(snapshot: &'a StoreSnapshot) -> Self {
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

    #[doc(hidden)]
    pub fn mission_of(&mut self, agent_id: &'a str) -> Option<&'a str> {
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
