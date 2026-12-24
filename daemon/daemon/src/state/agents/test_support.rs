use std::collections::BTreeMap;

use akort_proto::v1;

use super::{IndexedAgentTable, VISITED};
use crate::state::DaemonState;
use crate::state::secondary::Secondary;

pub(crate) fn agent(id: &str, thread_id: &str) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: id.into(),
            ..Default::default()
        }),
        thread_id: thread_id.into(),
        ..Default::default()
    }
}

/// The rows alone; reading them counts no visit.
pub(crate) fn rows(table: &IndexedAgentTable) -> &BTreeMap<String, v1::Agent> {
    &table.rows
}

pub(crate) fn by_thread(table: &IndexedAgentTable) -> &Secondary {
    &table.by_thread
}

pub(crate) fn reset_visited() {
    VISITED.set(0);
}

/// Agents reached on this thread since [`reset_visited`].
pub(crate) fn visited() -> usize {
    VISITED.get()
}

/// The entities `change` is scoped to.
pub(crate) fn change_entities(state: &DaemonState, change: &v1::event::Change) -> Vec<String> {
    crate::event_scope::event_scope(state, change).entities
}
