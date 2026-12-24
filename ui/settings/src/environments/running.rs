//! Which threads have agents working on which machine.

use std::collections::{BTreeMap, HashMap};

use super::*;
use akort_ui_kit::theme::AgentState;

/// Working agents per machine and thread; a thread's own total counts agents this app has not loaded.
#[derive(Default)]
pub(super) struct RunningThreads<'a>(HashMap<&'a str, BTreeMap<&'a str, u64>>);

impl<'a> RunningThreads<'a> {
    pub(super) fn of(session: &'a DesktopSession) -> Self {
        let snapshot = &session.snapshot;
        let mut elsewhere: HashMap<String, HashMap<&'a str, u64>> = HashMap::new();
        for (id, agent) in snapshot.agents.iter() {
            let host = agent.execution_environment_id.as_str();
            if host.is_empty() || AgentState::from_wire(agent.state) != Some(AgentState::Running) {
                continue;
            }
            if let Some(mission) = snapshot.agent_mission(id) {
                let hosts = elsewhere.entry(mission).or_default();
                *hosts.entry(host).or_default() += 1;
            }
        }
        let mut running = Self::default();
        for (id, mission) in snapshot.missions.iter() {
            let home = thread_environment_id(session, mission);
            let mut hosts = elsewhere.remove(id).unwrap_or_default();
            let loaded: u64 = hosts.values().sum();
            let total = mission.counts.map_or(0, |counts| counts.running);
            *hosts.entry(home).or_default() += total.saturating_sub(loaded);
            for (host, agents) in hosts.into_iter().filter(|(_, agents)| *agents > 0) {
                running
                    .0
                    .entry(host)
                    .or_default()
                    .insert(id.as_str(), agents);
            }
        }
        running
    }

    pub(super) fn count(&self, env_id: &str) -> usize {
        self.0.get(env_id).map_or(0, BTreeMap::len)
    }

    /// Thread titles with their working agents on one machine.
    pub(super) fn on(&self, session: &DesktopSession, env_id: &str) -> Vec<(String, u64)> {
        let threads = self.0.get(env_id).into_iter().flatten();
        threads
            .filter_map(|(id, agents)| {
                let mission = session.snapshot.missions.get(*id)?;
                Some((thread_display_title(session, mission), *agents))
            })
            .collect()
    }
}
