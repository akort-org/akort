//! Seeding and whole-daemon reads for unit tests, so no test names where rows are stored.

use std::collections::BTreeSet;

use akort_proto::v1;
use rusqlite::Connection;

use crate::daemon::AkortDaemon;
use crate::state::{DaemonState, ref_id};

/// Stores `item` in a detached snapshot, outside any transaction.
pub(crate) fn seed(state: &mut DaemonState, _sql: &Connection, item: v1::TranscriptItem) {
    state.tables.transcript.insert(ref_id(&item.r#ref), item);
}

/// Every row of every agent's thread.
pub(crate) fn agent_rows(daemon: &AkortDaemon) -> Vec<v1::TranscriptItem> {
    let threads: BTreeSet<String> = daemon.read(|state| {
        let agents = state.tables.agents.values();
        agents.map(|agent| agent.thread_id.clone()).collect()
    });
    threads
        .iter()
        .flat_map(|thread| daemon.transcript_rows(thread).expect("transcript rows"))
        .collect()
}
