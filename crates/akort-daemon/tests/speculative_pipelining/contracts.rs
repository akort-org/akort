//! Acceptance group 4b: a contract that moves on holds every lane written against the older version.

use std::collections::BTreeMap;

use akort_daemon::plan_engine::pipelining::{ContractBump, ReconcileReason, ReconcileState};

use crate::support::*;

fn bump(consumed: u64, published: u64) -> ContractBump {
    ContractBump {
        name: api(P),
        consumed,
        published,
    }
}

fn consumed(world: &World) -> BTreeMap<String, u64> {
    world.dep(N, P).consumed_contracts
}

/// The bump is recorded, unacknowledged, and still counted from the tip at which it was first seen.
#[track_caller]
fn assert_bumped(world: &World, expected: &ContractBump, observed_tip: &str) {
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::ContractBumped);
    assert_eq!(refusal.bumped_contracts, std::slice::from_ref(expected));
    let versions = format!(
        "{} v{}->v{}",
        expected.name, expected.consumed, expected.published
    );
    assert!(refusal.detail.contains(&versions), "{}", refusal.detail);
    let dep = world.dep(N, P);
    assert_eq!(dep.bump.expect("observed").observed_tip, observed_tip);
    assert_eq!(dep.consumed_contracts[&expected.name], expected.consumed);
}

async fn assert_not_landable(world: &World, head: &str) {
    let gate = world.gate(N).await;
    let reason = "speculative_contract_bumped".to_owned();
    assert!(gate.contains(&reason), "{gate:?}");
    assert_blocked(&world.land(N, head).await, "lane_blockers");
    assert!(!world.is_done(N));
}

/// 4b, acceptance group 4b.
#[tokio::test]
async fn contract_bump_needs_an_explicit_ack() {
    let (world, c1) = World::stacked("pipe-4b", lane(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "for v1\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.evidence(N, &c2, None).await;
    world.drain().await;

    world.publish(P, 1).await;
    assert_not_landable(&world, &c2).await;
    world.finish(P, &c1).await;
    assert_eq!(world.dep(N, P).state, ReconcileState::None, "not clean");
    world.drain().await;
    let v2 = bump(1, 2);
    assert_bumped(&world, &v2, &c2);
    assert_not_landable(&world, &c2).await;

    world.reconcile(N).await;
    assert_bumped(&world, &v2, &c2);
    world.git(N, &["reset", "-q", "--hard", &c1]);
    world.reconcile(N).await;
    assert_bumped(&world, &v2, &c2);
    world.git(N, &["reset", "-q", "--hard", &c2]);
    let c3 = world.commit(N, &[(N_FILE, "for v2\n")]);
    world.push(2, &c3).await;
    world.evidence(N, &c3, None).await;
    let background = "json_type(CAST(payload AS TEXT), '$.explicit') = 'null'";
    let pending = format!("state = 'pending' AND {background}");
    assert!(world.reconcile_rows(&pending) > 0, "a background run");
    world.drain().await;
    assert_bumped(&world, &v2, &c2);
    assert_not_landable(&world, &c3).await;

    world.reconcile(N).await;
    let dep = world.dep(N, P);
    assert_eq!((dep.state, dep.bump), (ReconcileState::Clean, None));
    assert_eq!(consumed(&world)[&api(P)], 2);
    assert_eq!(dep.proof, proof(&c1, &c3));
    assert_eq!(world.gate(N).await, [""; 0], "evidence at c3 covers it");

    world.publish(P, 2).await;
    assert_not_landable(&world, &c3).await;
    world.drain().await;
    assert_bumped(&world, &bump(2, 3), &c3);
    let c4 = world.commit(N, &[]);
    world.push(2, &c4).await;
    world.reconcile(N).await;
    assert_eq!(consumed(&world)[&api(P)], 3);
    assert_blocked(&world.land(N, &c4).await, "lane_blockers");
    world.evidence(N, &c4, None).await;
    world.drain().await;
    world.land_now(N, 2, &c4).await;
}

/// 4c
#[tokio::test]
async fn ack_before_upstream_done_drops_old_evidence() {
    let (world, c1) = World::stacked("pipe-4c", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "for v1\n")]);
    world.evidence(N, &c2, None).await;
    world.drain().await;
    world.publish(P, 1).await;
    world.drain().await;
    assert_bumped(&world, &bump(1, 2), &c2);
    assert!(world.attestation(N).is_some(), "a refusal drops nothing");

    let c3 = world.commit(N, &[(N_FILE, "for v2\n")]);
    world.reconcile(N).await;
    let dep = world.dep(N, P);
    assert_eq!((dep.state, dep.bump), (ReconcileState::None, None));
    assert_eq!(dep.final_sha, None);
    assert_eq!(consumed(&world)[&api(P)], 2);
    assert_eq!(world.attestation(N), None);
    let node = world.node(N);
    assert_eq!((node.verdict, node.reviewed_sha), (None, None));

    world.finish(P, &c1).await;
    world.git(N, &["reset", "-q", "--hard", &c2]);
    world.drain().await;
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.git(N, &["reset", "-q", "--hard", &c3]);
    world.evidence(N, &c3, None).await;
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}

/// 1g
#[tokio::test]
async fn late_contract_version_needs_an_ack() {
    let world = World::new("pipe-1g").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "for v1\n")]);
    world.publish(P, 1).await;
    world.finish(P, &c1).await;
    world.evidence(N, &c2, Some(&c1)).await;
    assert_eq!(consumed(&world)[&api(P)], 1, "the edge's minimum");
    let bumped = "speculative_contract_bumped".to_owned();
    assert!(world.gate(N).await.contains(&bumped));
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.drain().await;
    world.reconcile(N).await;
    assert_bumped(&world, &bump(1, 2), &c2);

    let c3 = world.commit(N, &[]);
    world.reconcile(N).await;
    assert_eq!(world.dep(N, P).state, ReconcileState::Clean);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.evidence(N, &c3, None).await;
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}
