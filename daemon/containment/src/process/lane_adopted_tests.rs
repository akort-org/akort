use chrono::{TimeZone, Utc};

use super::*;
use crate::storage::run_detached;

#[test]
fn only_the_leases_of_the_adopted_lane_count_as_moved() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        let mut held = Vec::new();
        for (resource, holder) in [("gpu", "lane-a"), ("cargo-build", "lane-b")] {
            tx.put(v1::PlanNode {
                id: holder.into(),
                ..Default::default()
            });
            let request = v1::AcquireLeaseRequest {
                resource_key: resource.into(),
                holder_id: holder.into(),
                slots: 1,
                ..Default::default()
            };
            acquire_lease(tx, &request)?;
            let leases = tx.rows::<v1::Lease>();
            let lease = leases.iter().find(|(_, lease)| lease.holder_id == holder);
            held.push(lease.expect("lease").0.clone());
        }
        lane_adopted(tx, "lane-a");
        let scopes = &tx.internal_ref().lease_scopes;
        assert_eq!(
            [&held[0], &held[1]].map(|id| scopes[id].moved),
            [true, false]
        );
        Ok(())
    })
    .expect("ledger")
    .expect("leases");
}
