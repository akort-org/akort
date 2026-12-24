//! One lane with a held file lock, and its remote dispatches.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::{DispatchState, PromotionState};
use crate::error::Rejection;
use crate::state::{DaemonState, NodeMeta};
use crate::storage::{Tx, run_detached};

pub(crate) const MISSION: &str = "mission-1";

#[doc(hidden)]
pub const LANE: &str = "lane-a";

#[doc(hidden)]
pub fn lock(path: &str, lane: &str, version: u64) -> v1::FileLock {
    let key = format!("repo:{path}");
    v1::FileLock {
        r#ref: Some(v1::Ref {
            kind: "file_locks".into(),
            id: key,
            revision: 1,
            environment_id: "env".into(),
        }),
        repo_id: "repo".into(),
        canonical_path: path.into(),
        holder_lane_id: lane.into(),
        ownership_version: version,
        grant_ref: Some(v1::Ref {
            kind: "grants".into(),
            id: "grant-1".into(),
            revision: 1,
            environment_id: "env".into(),
        }),
        acquired_at: None,
    }
}

#[doc(hidden)]
pub fn dispatch(tx: &Tx, state: DispatchState, promotion: PromotionState) {
    tx.sql()
        .execute(
            "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
                   owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
                   promotion_state, updated_cursor)
                 VALUES ('d1', ?1, ?2, 'agent', 'peer', 1, 1, 'b', 'd', 0, ?3, ?4, 0)",
            params![MISSION, LANE, state.as_str(), promotion.as_str()],
        )
        .expect("insert dispatch");
}

#[doc(hidden)]
pub fn state_with_lock() -> DaemonState {
    let mut state = DaemonState::default();
    state.internal.nodes.insert(
        LANE.into(),
        NodeMeta {
            mission_id: MISSION.into(),
            ..Default::default()
        },
    );
    run_detached(&mut state, "env", Utc.timestamp_opt(0, 0).unwrap(), |tx| {
        tx.put(v1::PlanNode {
            id: LANE.into(),
            ..Default::default()
        });
        tx.put(lock("src/held.rs", LANE, 1));
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
    state
}

#[doc(hidden)]
pub fn run(
    state: &mut DaemonState,
    decide: impl FnOnce(&mut Tx) -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    run_detached(state, "env", Utc.timestamp_opt(0, 0).unwrap(), decide).expect("ledger")
}

#[doc(hidden)]
pub fn code(result: Result<(), Rejection>) -> Option<IssueCode> {
    result.err().and_then(|rejection| rejection.code())
}
