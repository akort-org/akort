//! Wave 2 starts at C1 while Wave 1 is still in review; nothing about landing is relaxed.

use akort_daemon_kernel::pipelining::{ReconcileState, Upstream};
use akort_daemon_mcp::mcp::dispatch_builtin_tool;
use serde_json::json;

use super::support::*;
use crate::common::owner;

/// 1a
#[tokio::test]
async fn verified_edge_waits_for_done() {
    for unlock_on in [None, Some("verified")] {
        let world = World::new("pipe-1a").await;
        let edges = [Edge(P, N, unlock_on)];
        world
            .dag(&[seam(P, &[P_FILE]), seam(N, &[N_FILE])], &edges)
            .await;
        let c1 = world.open_upstream(P, P_FILE).await;
        let ran = world.run_ready(N).await;
        assert!(!world.running(N), "{unlock_on:?}: a mark unlocks nothing");
        assert_eq!(ran.get("speculative_lanes"), None);

        world.finish(P, &c1).await;
        world.run_ready(N).await;
        assert!(world.running(N));
        assert_eq!(world.upstream(N, P), None, "a verified edge owes nothing");
        assert_done(&world.mark_done(N).await);
    }
}

/// 1b, acceptance group 1.
#[tokio::test]
async fn code_ready_launch_blocks_landing() {
    let world = World::new("pipe-1b").await;
    let nodes = [lane(P, &[P_FILE]), lane(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    world.run_ready(P).await;
    world.start(P, &world.base).await;
    let c1 = world.commit(P, &[(P_FILE, "one\n")]);
    world.run_ready(N).await;
    assert!(!world.running(N), "an unmarked upstream holds Wave 2 back");

    world.mark(P, &c1).await;
    let outstanding = world.gate(P).await;
    assert!(outstanding.contains(&"no_linked_pr".to_owned()));
    assert_eq!((world.node(P).verdict, world.attestation(P)), (None, None));
    let ran = world.run_ready(N).await;
    assert!(world.running(N));
    let expected = json!([{
        "node_id": N, "prerequisite_id": P, "base_sha": c1, "branch": P,
        "contracts": { api(P): 1 }, "locks_pending": [],
    }]);
    assert_eq!(ran["speculative_lanes"], expected);

    let base_sha = ran["speculative_lanes"][0]["base_sha"].as_str();
    world.start(N, base_sha.expect("base")).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    assert_eq!(world.git(N, &["rev-parse", "HEAD^"]), c1);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.evidence(N, &c2, None).await;
    world.drain().await;
    let blocked = async || {
        assert_eq!(world.gate(N).await, ["prerequisite_unmet"]);
        assert_blocked(&world.mark_done(N).await, "use_land_lane");
        assert_blocked(&world.land(N, &c2).await, "lane_blockers");
        assert!(!world.is_done(N));
    };
    blocked().await;

    world.link_pr(P, 1).await;
    world.push(1, &c1).await;
    let base = world.base.clone();
    world.verify(P, &c1, Some(&base)).await;
    blocked().await;
    world.approve(P, &c1).await;
    blocked().await;
    world.land_now(P, 1, &c1).await;
    assert_eq!(world.gate(N).await, [""; 0]);
    world.land_now(N, 2, &c2).await;
}

/// 1b for a lane without a PR.
#[tokio::test]
async fn a_lane_without_a_pr_is_blocked_only_by_its_upstream() {
    let (world, c1) = World::stacked("pipe-1b2", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.evidence(N, &c2, None).await;
    world.drain().await;
    assert_eq!(world.gate(N).await, ["prerequisite_unmet"]);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.finish(P, &c1).await;
    assert_done(&world.mark_done(N).await);
}

/// 1c
#[tokio::test]
async fn invalid_unlock_on_is_diagnosed() {
    let world = World::new("pipe-1c").await;
    let edge = [Edge(P, N, Some("soon"))];
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    let refused = world.commit_dag(&nodes, &edge).await;
    assert_eq!(phase(&refused), "rejected", "{refused}");
    assert_eq!(refused["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT");
    let expected = json!({
        "code": "invalid_unlock_on", "severity": "error",
        "detail": "unlock_on must be verified or code_ready",
        "prerequisite_id": P, "dependent_id": N,
        "value": "soon", "allowed": ["verified", "code_ready"],
    });
    assert_eq!(refused["diagnostics"], json!([expected]));
    world.daemon.read(|s| {
        assert!(s.tables.plan_nodes.is_empty());
        assert!(s.tables.edges.is_empty());
        assert!(s.internal.pipelining.is_empty());
    });

    world.dag(&nodes, &[code_ready(P, N)]).await;
    world.open_upstream(P, P_FILE).await;
    world.run_ready(N).await;
    let late = world
        .commit_dag(&[seam("q", &["src/q.txt"])], &[code_ready("q", N)])
        .await;
    assert_eq!(phase(&late), "rejected", "{late}");
    let code = &late["diagnostics"][0]["code"];
    assert_eq!(code, "unlock_on_launched_dependent");
}

/// 1d
#[tokio::test]
async fn launch_after_done_owes_nothing() {
    let world = World::new("pipe-1d").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.finish(P, &c1).await;
    let ran = world.run_ready(N).await;
    assert_eq!(ran.get("speculative_lanes"), None);
    assert_eq!(world.upstream(N, P), Some(Upstream::AfterDone));
    assert_eq!(world.gate(N).await, [""; 0], "it lands as it does today");
    assert_done(&world.mark_done(N).await);
    assert_eq!(world.reconcile_rows("1"), 0);
}

/// 1e
#[tokio::test]
async fn late_work_keeps_its_obligation() {
    let world = World::new("pipe-1e").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    assert_eq!(world.upstream(N, P), None, "the lane was never launched");

    world.evidence(N, &c2, Some(&c1)).await;
    let dep = world.dep(N, P);
    assert_eq!((dep.base_sha, dep.final_sha), (c1, Some(f1.clone())));
    assert_eq!(world.gate(N).await, ["speculative_reconcile_pending"]);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.drain().await;
    let moved = world.tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.evidence(N, &moved, None).await;
    assert_done(&world.mark_done(N).await);
}

/// 1e when the upstream was never marked.
#[tokio::test]
async fn late_work_on_an_unmarked_upstream_owes_nothing() {
    let world = World::new("pipe-1e2").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    world.start(N, &world.base).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    let blockers = world.gate(N).await;
    assert!(blockers.contains(&"prerequisite_unmet".to_owned()));
    assert_blocked(&world.mark_done(N).await, "lane_blockers");

    assert_done(&world.mark_done(P).await);
    let base = world.base.clone();
    world.evidence(N, &c2, Some(&base)).await;
    assert_eq!(world.upstream(N, P), Some(Upstream::AfterDone));
    assert_eq!(world.reconcile_rows("1"), 0);
    assert_done(&world.mark_done(N).await);
}

/// 1f
#[tokio::test]
async fn compaction_waits_for_dependents() {
    let (world, c1) = World::stacked("pipe-1f", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.finish(P, &c1).await;
    world.release(P).await;
    assert_eq!(world.dep(N, P).state, ReconcileState::None);
    assert_blocked(&world.compact("m1", P).await, "speculative_deps");

    world.evidence(N, &c2, None).await;
    world.drain().await;
    assert_eq!(world.dep(N, P).state, ReconcileState::Clean);
    assert_blocked(&world.compact("m1", P).await, "speculative_deps");

    assert_done(&world.mark_done(N).await);
    let folded = world.compact("m1", P).await;
    assert_ne!(phase(&folded), "rejected", "{folded}");
    assert_eq!(world.upstream(N, P), None, "its rows went with it");
    world.daemon.read(|s| {
        assert!(!s.internal.pipelining.nodes.contains_key(P));
    });
}

#[tokio::test]
async fn compaction_removes_node_specs() {
    let mut world = World::new("pipe-compact-node-specs").await;
    world
        .dag(&[seam(P, &[P_FILE]), seam(N, &[N_FILE])], &[])
        .await;
    world.daemon.read(|s| {
        assert!(s.internal.node_specs.contains_key(P));
        assert!(s.internal.node_specs.contains_key(N));
    });

    assert_done(&world.mark_done(P).await);
    assert_blocked(&world.compact("m1", P).await, "file_locks");
    world.release(P).await;
    let folded = world.compact("m1", P).await;
    assert_ne!(phase(&folded), "rejected", "{folded}");
    world.daemon.read(|s| {
        assert!(!s.internal.node_specs.contains_key(P));
        assert!(s.internal.node_specs.contains_key(N));
    });
    world.restart();
    world.daemon.read(|s| {
        assert!(!s.internal.node_specs.contains_key(P));
        assert!(s.internal.node_specs.contains_key(N));
    });
}

/// The lane is verified before `run_ready` recorded what it owes, without naming a baseline.
#[tokio::test]
async fn a_late_verification_never_measures_a_lane_against_its_own_head() {
    let world = World::new("pipe-1e-scope").await;
    let nodes = [seam(P, &[P_FILE]), lane(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n"), (P_FILE, "not mine\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    assert_eq!(world.upstream(N, P), None, "nothing is recorded yet");

    let args = json!({ "action": "verify", "node_id": N, "head_sha": c2 });
    let actor = owner();
    let asked = dispatch_builtin_tool(&world.daemon, &actor, "akort.lane_verify", args);
    let refused = within(asked).await.expect_err("no baseline to pick");
    assert!(refused.to_string().contains("baseline_ref="), "{refused}");
    assert_eq!(world.attestation(N), None);

    let ran = world.verify(N, &c2, Some(&c1)).await;
    assert!(!ran.passed);
    let reason = ran.reason.unwrap_or_default();
    assert!(reason.contains(P_FILE), "{reason}");
}
