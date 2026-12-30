//! What the reads that race a revocation ask for, and the one commit that revokes and changes it all.

use akort_daemon_updater::updater::control::{
    PersistedPolicy, PersistedUpdateState, write_persisted_state,
};
use akort_proto::v1;
use prost::Message;

use super::live_target;
use crate::daemon::{Actor, AkortDaemon};
use crate::fixture::ids;
use crate::storage::Tx;

#[doc(hidden)]
pub const LANE: &str = ids::NODE_MAP_VIEW;

pub(crate) const RECOVERY: &str = "recovery-raced";

#[doc(hidden)]
pub const PARKED: &str = "receipt-parked";

#[doc(hidden)]
pub const QUERIED: &str = "receipt-queried";

pub(crate) fn unsupported<E>(_: E) -> crate::error::Rejection {
    crate::error::issue(v1::IssueCode::Unsupported)
}

#[doc(hidden)]
pub fn phone() -> Actor {
    Actor::device("principal-owner", ids::DEVICE_PHONE)
}

#[doc(hidden)]
pub fn milestone(id: &str) -> v1::ListMilestoneRangeRequest {
    v1::ListMilestoneRangeRequest {
        milestone_id: id.into(),
        ..Default::default()
    }
}

#[doc(hidden)]
pub fn lane_blockers(kind: &str) -> v1::ListBlockersRequest {
    v1::ListBlockersRequest {
        blockers: Some(v1::Ref {
            kind: kind.into(),
            id: LANE.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[doc(hidden)]
pub fn receipt_query(actor: &Actor) -> v1::ReceiptQuery {
    v1::ReceiptQuery {
        environment_id: ids::ENV_LOCAL.into(),
        device_id: actor.device.clone(),
        client_request_id: QUERIED.into(),
    }
}

#[doc(hidden)]
pub fn recovery_outcomes() -> v1::ListRecoveryOutcomesRequest {
    v1::ListRecoveryOutcomesRequest {
        recovery_id: RECOVERY.into(),
        idempotency_key: "key".into(),
        page: None,
    }
}

/// Seeds the rows the sites read that the fixture lacks.
#[doc(hidden)]
pub async fn seed(daemon: &AkortDaemon) {
    let submitted = akort_proto::new_request_id();
    let acquired = daemon
        .submit(
            &phone(),
            v1::AcquireLeaseRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: submitted.clone(),
                    target: Some(live_target()),
                    expected_revision: 0,
                    device_id: ids::DEVICE_PHONE.into(),
                }),
                resource_key: "compile".into(),
                holder_id: "holder-phone".into(),
                slots: 1,
                ..Default::default()
            },
        )
        .await
        .expect("submit");
    assert_eq!(acquired.phase, Some(v1::ReceiptPhase::Completed as i32));
    daemon
        .host(move |tx| {
            rename_receipt(tx, &submitted, PARKED)?;
            let batch =
                "INSERT INTO recovery_batches (recovery_id, revision, body) VALUES (?1, 1, x'')";
            tx.sql.execute(batch, [RECOVERY]).map_err(unsupported)?;
            let attempt =
                "INSERT INTO recovery_attempts VALUES (?1, 'key', 'owner', '', '', 0, 0, 1)";
            tx.sql.execute(attempt, [RECOVERY]).map_err(unsupported)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seeded");
}

#[doc(hidden)]
pub fn set_revoked(tx: &mut Tx, revoked: bool) {
    for id in [ids::DEVICE_PHONE, "desktop-local"] {
        let mut device = tx.get::<v1::Device>(id).cloned().unwrap_or(v1::Device {
            r#ref: Some(tx.make_ref("devices", id, 1)),
            ..Default::default()
        });
        device.revoked = revoked;
        tx.put(device);
    }
}

#[doc(hidden)]
pub fn rename_receipt(tx: &mut Tx, from: &str, to: &str) -> Result<(), crate::error::Rejection> {
    let rename = "UPDATE receipts SET client_request_id = ?2 WHERE client_request_id = ?1";
    tx.sql.execute(rename, [from, to]).map_err(unsupported)?;
    Ok(())
}

/// One commit that revokes every caller and changes what every site answers.
#[doc(hidden)]
pub async fn revoke_and_change(daemon: &AkortDaemon, round: u64) {
    daemon
        .host(move |tx| {
            set_revoked(tx, true);
            let mut lane = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
            lane.revision += 1;
            tx.put(lane);
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", &format!("raced-{round}"), 1)),
                lane_id: LANE.into(),
                source_lane_id: LANE.into(),
                ..Default::default()
            });
            let archived = v1::ArchivedNode {
                milestone_id: ids::MILESTONE_01.into(),
                node_id: format!("raced-{round}"),
                range_ordinal: 100 + round,
                ..Default::default()
            };
            tx.sql
                .execute(
                    "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, 1)",
                    rusqlite::params![
                        ids::MISSION_LIVE,
                        archived.node_id,
                        archived.milestone_id,
                        archived.range_ordinal as i64,
                        archived.encode_to_vec()
                    ],
                )
                .map_err(unsupported)?;
            tx.sql
                .execute("UPDATE recovery_attempts SET remaining_unresolved = remaining_unresolved + 1", [])
                .map_err(unsupported)?;
            rename_receipt(tx, PARKED, QUERIED)?;
            let update = PersistedUpdateState {
                revision: round + 1,
                policy: PersistedPolicy {
                    auto_check: false,
                    auto_stage: false,
                    channel: 1,
                    ..Default::default()
                },
                phase: 1,
                last_error: Some(format!("raced-{round}")),
                ..Default::default()
            };
            write_persisted_state(tx.sql, &update)
        })
        .await
        .expect("host")
        .expect("revoked");
}
