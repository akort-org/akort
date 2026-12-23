//! S8 ownership interlock: both guards run inside the writer transaction, before its commit.

use super::{DispatchState, PromotionState};
use crate::error::{Rejection, issue};
use crate::storage::{Decision, Tx};
use crate::{plan_engine, v1};
use akort_proto::v1::IssueCode;

fn uncertain() -> Rejection {
    issue(IssueCode::OwnershipUncertain)
}

#[derive(Debug, Clone, Copy)]
enum Scope<'a> {
    Mission(&'a str),
    MissionLane(&'a str, &'a str),
    /// A lane whose plan node (and so mission) is unknown to this host.
    Lane(&'a str),
}

fn exists(tx: &Tx, condition: &str, scope: Scope) -> Result<bool, Rejection> {
    let (filter, args): (&str, Vec<&str>) = match scope {
        Scope::Mission(mission) => ("mission_id = ?1", vec![mission]),
        Scope::MissionLane(mission, lane) => {
            ("mission_id = ?1 AND lane_id = ?2", vec![mission, lane])
        }
        Scope::Lane(lane) => ("lane_id = ?1", vec![lane]),
    };
    let sql =
        format!("SELECT EXISTS (SELECT 1 FROM remote_dispatches WHERE {filter} AND {condition})");
    tx.sql()
        .prepare_cached(&sql)
        .and_then(|mut stmt| stmt.query_row(rusqlite::params_from_iter(args), |row| row.get(0)))
        .map_err(|_| issue(IssueCode::Unsupported))
}

fn reserved(tx: &Tx, scope: Scope) -> Result<(), Rejection> {
    let condition = format!("promotion_state = '{}'", PromotionState::Reserved.as_str());
    match exists(tx, &condition, scope)? {
        true => Err(uncertain()),
        false => Ok(()),
    }
}

fn active(tx: &Tx, scope: Scope) -> Result<(), Rejection> {
    let states = DispatchState::ACTIVE
        .iter()
        .map(|state| format!("'{}'", state.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    match exists(tx, &format!("state IN ({states})"), scope)? {
        true => Err(uncertain()),
        false => Ok(()),
    }
}

fn scope<'a>(mission_id: &'a str, lane_id: Option<&'a str>) -> Scope<'a> {
    match lane_id {
        Some(lane) => Scope::MissionLane(mission_id, lane),
        None => Scope::Mission(mission_id),
    }
}

/// `OWNERSHIP_UNCERTAIN` while any promotion of the mission (or one lane of it) is reserved.
pub fn promotion_reserved(
    tx: &Tx,
    mission_id: &str,
    lane_id: Option<&str>,
) -> Result<(), Rejection> {
    reserved(tx, scope(mission_id, lane_id))
}

/// `OWNERSHIP_UNCERTAIN` while a dispatch of the mission (or one lane of it) is non-terminal.
pub fn dispatch_active(tx: &Tx, mission_id: &str, lane_id: Option<&str>) -> Result<(), Rejection> {
    active(tx, scope(mission_id, lane_id))
}

/// Both guards: Handoff, ReleaseFiles, fence advances outside ForceFence, and same-lane re-dispatch.
pub fn ownership_settled(
    tx: &Tx,
    mission_id: &str,
    lane_id: Option<&str>,
) -> Result<(), Rejection> {
    promotion_reserved(tx, mission_id, lane_id)?;
    dispatch_active(tx, mission_id, lane_id)
}

fn lane_settled(tx: &Tx, lane_id: &str) -> Result<(), Rejection> {
    let mission = tx
        .internal_ref()
        .nodes
        .get(lane_id)
        .map(|meta| meta.mission_id.clone());
    let scope = match &mission {
        Some(mission) => Scope::MissionLane(mission, lane_id),
        None => Scope::Lane(lane_id),
    };
    reserved(tx, scope)?;
    active(tx, scope)
}

/// The `ReleaseFilesRequest` route (`daemon.rs:413`): both S8 guards, then the unchanged release.
pub(crate) fn guarded_release_files(tx: &mut Tx, request: &v1::ReleaseFilesRequest) -> Decision {
    let grant_id = request.grant_ref.as_ref().map(|grant| grant.id.as_str());
    let lane = tx
        .rows::<v1::FileLock>()
        .values()
        .find(|lock| lock.grant_ref.as_ref().map(|grant| grant.id.as_str()) == grant_id)
        .map(|lock| lock.holder_lane_id.clone());
    if let Some(lane) = lane {
        lane_settled(tx, &lane)?;
    }
    plan_engine::release_files(tx, request)
}

/// Pre-commit guard: every staged put by a dispatched or promoting lane must keep a path that lane held.
pub fn check_writes(tx: &Tx) -> Result<(), Rejection> {
    let mut acquiring: Vec<String> = tx
        .file_lock_puts()
        .filter(|(put, before)| {
            !before
                .as_ref()
                .is_some_and(|before| before.holder_lane_id == put.holder_lane_id)
        })
        .map(|(put, _)| put.holder_lane_id)
        .collect();
    acquiring.sort();
    acquiring.dedup();
    acquiring.iter().try_for_each(|lane| lane_settled(tx, lane))
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use std::sync::Arc;

    use rusqlite::params;
    use tokio::sync::Notify;

    use super::*;
    use crate::state::{DaemonState, NodeMeta};
    use crate::storage::{Accepted, CommandEnvelope, OpenOptions, Store, run_detached};

    const MISSION: &str = "mission-1";
    const LANE: &str = "lane-a";

    fn lock(path: &str, lane: &str, version: u64) -> v1::FileLock {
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

    fn dispatch(tx: &Tx, state: DispatchState, promotion: PromotionState) {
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

    fn state_with_lock() -> DaemonState {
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

    fn run(
        state: &mut DaemonState,
        decide: impl FnOnce(&mut Tx) -> Result<(), Rejection>,
    ) -> Result<(), Rejection> {
        run_detached(state, "env", Utc.timestamp_opt(0, 0).unwrap(), decide).expect("ledger")
    }

    fn code(result: Result<(), Rejection>) -> Option<IssueCode> {
        result.err().and_then(|rejection| rejection.code())
    }

    #[test]
    fn same_lane_new_path_is_rejected_while_dispatch_active() {
        let mut state = state_with_lock();
        let result = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::None);
            tx.put(lock("src/new.rs", LANE, 1));
            check_writes(tx)
        });
        assert_eq!(code(result), Some(IssueCode::OwnershipUncertain));
    }

    #[test]
    fn before_image_is_used_not_the_mutated_projection() {
        let mut state = state_with_lock();
        let result = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Completed, PromotionState::Reserved);
            tx.put(lock("src/new.rs", LANE, 1));
            tx.put(lock("src/new.rs", LANE, 2));
            check_writes(tx)
        });
        assert_eq!(
            code(result),
            Some(IssueCode::OwnershipUncertain),
            "a second put of a fresh key must still compare against the empty before-image"
        );
    }

    #[test]
    fn same_path_version_bump_is_allowed() {
        let mut state = state_with_lock();
        let result = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::Reserved);
            tx.put(lock("src/held.rs", LANE, 2));
            check_writes(tx)
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn grants_without_dispatch_are_untouched() {
        let mut state = state_with_lock();
        let result = run(&mut state, |tx| {
            tx.put(lock("src/new.rs", LANE, 1));
            check_writes(tx)
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn force_fence_checks_only_promotion_reserved() {
        let mut state = state_with_lock();
        let active_only = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::None);
            assert_eq!(
                code(dispatch_active(tx, MISSION, Some(LANE))),
                Some(IssueCode::OwnershipUncertain)
            );
            promotion_reserved(tx, MISSION, Some(LANE))
        });
        assert_eq!(
            active_only,
            Ok(()),
            "ForceFence may move an active dispatch"
        );
        let reserved = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::Reserved);
            promotion_reserved(tx, MISSION, None)
        });
        assert_eq!(code(reserved), Some(IssueCode::OwnershipUncertain));
    }

    #[test]
    fn guarded_release_files_blocks_while_promotion_reserved() {
        let mut state = state_with_lock();
        let request = v1::ReleaseFilesRequest {
            grant_ref: lock("src/held.rs", LANE, 1).grant_ref,
            ..Default::default()
        };
        let blocked = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Completed, PromotionState::Reserved);
            guarded_release_files(tx, &request).map(|_| ())
        });
        assert_eq!(code(blocked), Some(IssueCode::OwnershipUncertain));
        let released = run(&mut state, |tx| {
            guarded_release_files(tx, &request).map(|_| ())
        });
        assert_eq!(released, Ok(()));
    }

    #[test]
    fn a_put_later_overwritten_or_removed_is_still_checked() {
        let mut state = state_with_lock();
        let overwritten = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::None);
            tx.put(lock("src/new.rs", LANE, 1));
            tx.put(lock("src/new.rs", "lane-b", 1));
            check_writes(tx)
        });
        assert_eq!(code(overwritten), Some(IssueCode::OwnershipUncertain));
        let removed = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Running, PromotionState::None);
            tx.put(lock("src/new.rs", LANE, 1));
            tx.remove::<v1::FileLock>("repo:src/new.rs");
            check_writes(tx)
        });
        assert_eq!(code(removed), Some(IssueCode::OwnershipUncertain));
    }

    #[test]
    fn lane_without_node_meta_is_scoped_by_lane_alone() {
        let mut state = DaemonState::default();
        let result = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Dispatched, PromotionState::None);
            tx.put(lock("src/new.rs", LANE, 1));
            check_writes(tx)
        });
        assert_eq!(code(result), Some(IssueCode::OwnershipUncertain));
        let other_lane = run(&mut state, |tx| {
            dispatch(tx, DispatchState::Dispatched, PromotionState::None);
            tx.put(lock("src/other.rs", "lane-z", 1));
            check_writes(tx)
        });
        assert_eq!(other_lane, Ok(()));
    }

    fn open_store(name: &str) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");
        (dir, store)
    }

    #[tokio::test]
    async fn the_writer_rejects_the_whole_transaction_before_commit() {
        let (dir, store) = open_store("interlock-writer");
        store
            .run(|w| {
                w.internal(|tx| {
                    dispatch(tx, DispatchState::Running, PromotionState::None);
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("writer")
            .expect("seed");
        let internal = store
            .run(|w| {
                w.internal(|tx| {
                    tx.put(lock("src/new.rs", LANE, 1));
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("writer");
        assert_eq!(code(internal), Some(IssueCode::OwnershipUncertain));

        let envelope = CommandEnvelope {
            method: "GrantFilesRequest",
            actor: "owner".into(),
            device: "desktop-local".into(),
            request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: "env".into(),
                owner_epoch: 1,
                ..Default::default()
            }),
            request: b"grant".to_vec(),
            redacted_request: None,
        };
        let receipt = store
            .run(move |w| {
                w.command(&envelope, |tx| {
                    tx.put(lock("src/new.rs", LANE, 1));
                    Ok(Accepted::completed(1, None))
                })
            })
            .await
            .expect("run")
            .expect("commit");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            receipt.issue.and_then(|issue| issue.code),
            Some(IssueCode::OwnershipUncertain as i32)
        );
        let persisted: i64 = store
            .run(|w| {
                w.internal(|tx| {
                    Ok(tx
                        .sql()
                        .query_row(
                            "SELECT COUNT(*) FROM entities WHERE kind = 'file_locks'",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap_or(-1))
                })
            })
            .await
            .expect("run")
            .expect("writer")
            .expect("count");
        assert_eq!(persisted, 0, "no FileLock row reached the ledger");
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
