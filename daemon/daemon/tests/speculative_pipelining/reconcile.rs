//! Acceptance group 3: a changed upstream is merged into its dependents once, and old evidence never lands.

use akort_daemon::plan_engine::pipelining::{ReconcileReason, ReconcileState};
use akort_daemon::v1::IssueCode;

use crate::common::{assert_accepted, assert_rejected};
use crate::support::*;

/// 3a, acceptance group 3.
#[tokio::test]
async fn disjoint_final_auto_reconciles() {
    let (world, c1) = World::stacked("pipe-3a", lane(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.evidence(N, &c2, None).await;
    world.drain().await;
    let f1 = world.commit(P, &[(P_FILE, "one\ntwo\nfinal\n")]);
    world.finish(P, &f1).await;
    assert_eq!(world.gate(N).await, ["speculative_reconcile_pending"]);
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");

    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    let parents = world.git(N, &["show", "-s", "--format=%P", &moved]);
    assert_eq!(parents, format!("{c2} {f1}"));
    assert_eq!(read(&world.tree(N), P_FILE), "one\ntwo\nfinal\n");
    assert_eq!(read(&world.tree(N), N_FILE), "n\n");
    assert_eq!(world.attestation(N), None);
    let node = world.node(N);
    assert_eq!((node.verdict, node.reviewed_sha), (None, None));
    let gate = world.gate(N).await;
    for reason in [
        "review_missing_or_stale",
        "speculative_lineage_unproven",
        "verification_missing",
    ] {
        assert!(gate.contains(&reason.to_owned()), "{reason}: {gate:?}");
    }
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");

    world.push(2, &moved).await;
    let stale = world.try_verify(N, &c2, Some(&c1)).await;
    assert_eq!(phase(&stale), "rejected", "{stale}");
    assert_eq!(stale["issue"]["code"], "ISSUE_CODE_STALE_TURN", "{stale}");
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");
    assert_blocked(&world.land(N, &moved).await, "lane_blockers");

    let verified = world.verify(N, &moved, None).await;
    assert!(verified.passed, "{verified:?}");
    assert_eq!(
        verified.manifest.counts.files, 1,
        "only the lane's own file"
    );
    world.drain().await;
    let unreviewed = ["fix_now_rereview_required", "review_missing_or_stale"];
    assert_eq!(world.gate(N).await, unreviewed);
    assert_blocked(&world.land(N, &moved).await, "lane_blockers");
    world.approve(N, &moved).await;
    assert_eq!(world.gate(N).await, [""; 0]);
    world.land_now(N, 2, &moved).await;
}

/// 3b
#[tokio::test]
async fn second_round_lane_can_be_reapproved() {
    let (world, _) = World::stacked("pipe-3b", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    assert!(world.verify(N, &c2, None).await.passed);
    world.drain().await;
    for name in ["first", "second"] {
        let reviewer = world.reviewer(N, name, &c2).await;
        assert_accepted(&world.submit_review(&reviewer).await);
    }
    let third = world.reviewer(N, "third", &c2).await;
    let capped = world.submit_review(&third).await;
    assert_rejected(&capped, IssueCode::GateBlocked);

    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert!(world.verify(N, &moved, None).await.passed);
    let fourth = world.reviewer(N, "fourth", &moved).await;
    assert_accepted(&world.submit_review(&fourth).await);
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}

const Q: &str = "q";
const Q_FILE: &str = "src/q.txt";

/// 3f
#[tokio::test]
async fn two_prerequisites() {
    let world = World::new("pipe-3f").await;
    let nodes = [seam(P, &[P_FILE]), seam(Q, &[Q_FILE]), seam(N, &[N_FILE])];
    let edges = [code_ready(P, N), code_ready(Q, N)];
    world.dag(&nodes, &edges).await;
    let c1p = world.open_upstream(P, P_FILE).await;
    world.run_ready(N).await;
    assert!(!world.running(N), "one upstream is not marked yet");
    let c1q = world.open_upstream(Q, Q_FILE).await;
    let lanes = world.run_ready(N).await["speculative_lanes"].clone();
    assert_eq!(lanes.as_array().expect("lanes").len(), 2);
    world.start(N, &c1p).await;
    world.git(N, &["merge", "-q", "-m", "join", &c1q]);
    let c2 = world.commit(N, &[(N_FILE, "n\n"), (P_FILE, "lane\n")]);

    let f1p = world.commit(P, &[(P_FILE, "final\n")]);
    let f1q = world.commit(Q, &[(Q_FILE, "final\n")]);
    world.finish(P, &f1p).await;
    world.finish(Q, &f1q).await;
    world.drain().await;
    assert_eq!(world.clean_tip(N), c2, "one conflict holds the whole lane");
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::Conflict);
    assert_eq!(refusal.paths, [P_FILE]);
    assert_eq!(world.dep(N, Q).state, ReconcileState::None);

    world.git(N, &["merge", "-q", "-X", "theirs", "-m", "by hand", &f1p]);
    let by_hand = world.tip(N);
    world.reconcile(N).await;
    let moved = world.clean_tip(N);
    let parents = world.git(N, &["show", "-s", "--format=%P", &moved]);
    assert_eq!(parents, format!("{by_hand} {f1q}"));
    world.assert_reconciled(N, P, &f1p, &moved);
    world.assert_reconciled(N, Q, &f1q, &moved);

    let verified = world.verify(N, &moved, None).await;
    assert!(verified.passed, "{verified:?}");
    assert_eq!(
        verified.manifest.counts.files, 1,
        "only the lane's own file"
    );
    let baseline = world.attestation(N).expect("attested").baseline_id;
    assert!(world.contains(&baseline, &f1p) && world.contains(&baseline, &f1q));
    world.approve(N, &moved).await;
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}

const X: &str = "x";
const X_FILE: &str = "src/x.txt";

/// 3g
#[tokio::test]
async fn chain_of_three() {
    let world = World::new("pipe-3g").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE]), seam(X, &[X_FILE])];
    let edges = [code_ready(P, N), code_ready(N, X)];
    world.dag(&nodes, &edges).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.run_ready(N).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.mark(N, &c2).await;
    world.run_ready(X).await;
    world.start(X, &c2).await;
    let c3 = world.commit(X, &[(X_FILE, "x\n")]);
    world.evidence(X, &c3, None).await;
    world.drain().await;
    assert_eq!(world.dep(X, N).base_sha, c2);
    assert_eq!(world.upstream(X, P), None, "each edge is its own dep");

    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let f2 = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &f2);
    assert_eq!(world.clean_tip(X), c3, "its own upstream is not done yet");
    assert_eq!(world.gate(X).await, ["prerequisite_unmet"]);
    world.evidence(N, &f2, None).await;
    world.drain().await;
    assert_done(&world.mark_done(N).await);

    world.drain().await;
    let moved = world.clean_tip(X);
    world.assert_reconciled(X, N, &f2, &moved);
    assert!(world.contains(&moved, &f1));
    let verified = world.verify(X, &moved, None).await;
    assert!(verified.passed, "{verified:?}");
    assert_eq!(verified.manifest.counts.files, 1);
    world.approve(X, &moved).await;
    world.drain().await;
    assert_done(&world.mark_done(X).await);
}

/// 5c
#[tokio::test]
async fn force_push_back_is_caught() {
    let (world, c1) = World::stacked("pipe-5c", lane(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    world.push(2, &moved).await;
    world.evidence(N, &moved, None).await;
    world.drain().await;
    assert_eq!(world.gate(N).await, [""; 0]);

    world.push(2, &c2).await;
    world.evidence(N, &c2, Some(&c1)).await;
    assert_eq!(world.gate(N).await, ["speculative_lineage_unproven"]);
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");
    world.drain().await;
    let gate = world.gate(N).await;
    assert_eq!(gate, ["speculative_lineage_unproven"]);
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");
    assert_eq!(world.clean_tip(N), moved);
}

/// A PR has no head until the forge sync first sees it; the lane still has a branch to reconcile.
#[tokio::test]
async fn a_pr_not_observed_yet_does_not_stop_the_reconcile() {
    let (world, _) = World::stacked("pipe-pr-head", lane(N, &[N_FILE])).await;
    world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 2).await;
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
}
