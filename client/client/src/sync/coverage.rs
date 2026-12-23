//! What an interest delivers, and whether it has missed any of it.

use super::{Collection, Interest, InterestSpec, InterestTable, Phase};

impl InterestSpec {
    /// Lists a collection of the whole environment, with no filter and no narrower target.
    pub(crate) fn is_unscoped(&self) -> bool {
        let t = &self.target;
        let scopes = [
            &t.project_id,
            &t.mission_id,
            &t.node_id,
            &t.thread_id,
            &t.turn_id,
            &t.entity_id,
        ];
        self.filter.is_empty() && scopes.iter().all(|scope| scope.is_none())
    }

    /// Delivers every change of the environment, and with them the messages of every thread.
    pub(crate) fn follows_everything(&self) -> bool {
        self.collection == Collection::All && self.is_unscoped()
    }
}

impl InterestTable {
    /// The interests that have missed no change since their load: the live ones, and those resuming where they stopped.
    pub(crate) fn unbroken(&self) -> impl Iterator<Item = &InterestSpec> {
        let is_unbroken = |i: &&Interest| {
            matches!(
                i.phase,
                Phase::Live { .. } | Phase::Subscribing { after: Some(_) }
            )
        };
        self.interests.values().filter(is_unbroken).map(|i| &i.spec)
    }

    pub(crate) fn live(&self) -> impl Iterator<Item = &InterestSpec> {
        self.interests
            .values()
            .filter(|i| matches!(i.phase, Phase::Live { .. }))
            .map(|i| &i.spec)
    }
}
