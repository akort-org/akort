//! Lanes whose enforced baseline an upstream can change, and runs that must not be lost to ordering.

use rusqlite::params;

use super::*;
use crate::plan_engine::pipelining::ReconcileBaseline;
use crate::plan_engine::test_support::{
    adopt_epoch_key, clear_adoption_baseline, mission_owner_stamp,
};

/// Stores a live adoption of N at `at`, as `adopt_agent` does.
fn adopt(tx: &mut Tx, at: char) -> Result<(), Rejection> {
    let mut node = live_node(tx, N)?;
    node.owner = "agent".to_owned();
    tx.put(node);
    let internal = tx.internal();
    let record = internal
        .node_design_adoption
        .entry(N.to_owned())
        .or_default();
    record.adopted_at_sha = Some(sha(at));
    record.adopted_by = Some("agent".to_owned());
    let stamp = mission_owner_stamp(tx.state(), MISSION);
    let sql = "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)";
    tx.sql
        .execute(sql, params![adopt_epoch_key(N), stamp])
        .expect("stamp");
    Ok(())
}

#[tokio::test]
async fn an_unchanged_upstream_of_an_adopted_lane_waits_for_a_run() {
    for (stored, attested) in [(false, true), (true, true), (false, false)] {
        let f = Fixture::new().await;
        f.run(move |tx| {
            adopt(tx, '0')?;
            if stored {
                let (sha, conflicts) = (sha('5'), Vec::new());
                store::put_baseline(tx, N, ReconcileBaseline { sha, conflicts })?;
            }
            if attested {
                attest(tx, '2', Some(true));
            }
            on_done(tx, P, Some(&sha('1')))
        })
        .await;
        let owed = f.owed(N);
        assert_eq!(owed.state, ReconcileState::None);
        assert_eq!(owed.final_sha, Some(sha('1')));
        assert_eq!(owed.proof, Some(proof('1')));
        assert_eq!(f.intents().await, [(N.to_owned(), Intent::default())]);
        assert_eq!(f.attestation().is_some(), attested, "the run decides");
    }
}

#[tokio::test]
async fn an_unchanged_upstream_is_clean_again_once_the_adoption_is_void() {
    let f = Fixture::new().await;
    f.run(|tx| {
        adopt(tx, '0')?;
        clear_adoption_baseline(tx, N)?;
        on_done(tx, P, Some(&sha('1')))
    })
    .await;
    assert_eq!(f.owed(N).state, ReconcileState::Clean);
    assert!(f.intents().await.is_empty());
}

#[tokio::test]
async fn an_attestation_at_a_proven_head_still_runs_an_unsettled_final() {
    let f = Fixture::new().await;
    f.run(|tx| {
        let proof = Some(proof('4'));
        put(tx, N, SpeculativeDep { proof, ..dep() })?;
        on_done(tx, P, Some(&sha('1')))
    })
    .await;
    assert!(f.intents().await.is_empty(), "left to the next attestation");
    f.run(|tx| {
        attest(tx, '2', Some(true));
        on_attested(tx, N)
    })
    .await;
    assert_eq!(f.intents().await, [(N.to_owned(), Intent::default())]);
}
