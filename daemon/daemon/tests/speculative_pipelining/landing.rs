//! Acceptance group 2: an unchanged upstream costs its dependents nothing, and only exact evidence lands.

use akort_daemon::plan_engine::pipelining::{ReconcileReason, ReconcileState};

use super::support::*;

/// 2. The body runs in a process of its own, whose `git` is counted.
#[tokio::test]
async fn unchanged_upstream_lands_without_git() {
    let Some(git) =
        CountedGit::here("speculative_pipelining::landing::unchanged_upstream_lands_without_git")
    else {
        return;
    };
    let world = World::new("pipe-2").await;
    let nodes = [lane(P, &[P_FILE]), lane(N, &[N_FILE, P_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    let ran = world.run_ready(N).await;
    let pending = &ran["speculative_lanes"][0]["locks_pending"];
    assert_eq!(pending, &serde_json::json!([P_FILE]));
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.evidence(N, &c2, None).await;
    world.drain().await;
    assert_eq!(world.dep(N, P).proof, proof(&c1, &c2));
    let (attested, reviewed) = (world.attestation(N).expect("attested"), world.node(N));
    let rows = world.reconcile_rows("1");

    let base = world.base.clone();
    world.link_pr(P, 1).await;
    world.push(1, &c1).await;
    world.evidence(P, &c1, Some(&base)).await;
    let runs = git.runs();
    let by_daemon = |run: &String| run.contains("--no-replace-objects");
    assert!(runs.iter().any(by_daemon), "the daemon's git is counted");
    world.land_now(P, 1, &c1).await;
    world.drain().await;
    assert_eq!(git.runs(), runs, "the completion of P ran git");

    assert_eq!(world.dep(N, P).state, ReconcileState::Clean);
    assert_eq!(world.reconcile_rows("1"), rows, "no run was queued");
    assert_eq!(world.clean_tip(N), c2, "nothing was rebased");
    let locks = world.inspect(N).await["file_locks"].clone();
    assert_eq!(locks, serde_json::json!([N_FILE, P_FILE]), "handed off");
    let (carried, node) = (world.attestation(N).expect("attested"), world.node(N));
    assert_eq!(carried.attempt_id, attested.attempt_id);
    assert!(node.evidence_revision > reviewed.evidence_revision);
    assert_eq!(carried.evidence_revision, node.evidence_revision);
    let verdict = |node: &akort_daemon::v1::PlanNode| {
        let reviews = (node.review_count, node.review_generation);
        (node.verdict, node.reviewed_sha.clone(), reviews)
    };
    assert_eq!(verdict(&node), verdict(&reviewed));
    assert_eq!(world.gate(N).await, [""; 0]);
    world.land_now(N, 2, &c2).await;
}

/// Group 2: a clean lane still needs its own verification and approval.
#[tokio::test]
async fn a_clean_lane_lands_only_once_verified_and_approved() {
    let (world, c1) = World::stacked("pipe-2v", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.reconcile(N).await;
    assert_eq!(world.dep(N, P).proof, proof(&c1, &c2));
    let rows = world.reconcile_rows("1");
    world.finish(P, &c1).await;
    assert_eq!(world.dep(N, P).state, ReconcileState::Clean);
    assert_eq!(world.reconcile_rows("1"), rows);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    assert!(world.verify(N, &c2, None).await.passed);
    world.drain().await;
    assert_eq!(world.gate(N).await, ["review_missing_or_stale"]);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.approve(N, &c2).await;
    assert_eq!(world.clean_tip(N), c2);
    assert_done(&world.mark_done(N).await);
}

/// 2b
#[tokio::test]
async fn a_mark_proof_does_not_vouch_for_c1() {
    let (world, c1) = World::stacked("pipe-2b", seam(N, &[N_FILE])).await;
    world.git(P, &["commit", "-q", "--amend", "-m", "amended"]);
    let amended = world.tip(P);
    assert_ne!(amended, c1);
    world.mark(P, &amended).await;
    assert_eq!(world.dep(N, P).base_sha, c1, "a new mark moves no lane");
    world.git(N, &["reset", "-q", "--hard", &amended]);
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.evidence(N, &c2, Some(&amended)).await;
    world.drain().await;
    assert_eq!(world.dep(N, P).proof, proof(&amended, &c2));

    world.git(P, &["reset", "-q", "--hard", &c1]);
    world.finish(P, &c1).await;
    let dep = world.dep(N, P);
    assert_eq!((dep.state, dep.final_sha), (ReconcileState::None, Some(c1)));
    assert_eq!(world.gate(N).await, ["speculative_reconcile_pending"]);
    world.drain().await;
    assert_eq!(world.refusal(N, P).reason, ReconcileReason::NoSafeBase);
    assert_eq!(world.clean_tip(N), c2);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
}

/// 2c
#[tokio::test]
async fn completion_while_the_first_proof_is_pending() {
    let (world, c1) = World::stacked("pipe-2c", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.evidence(N, &c2, None).await;
    let attempt = world.attestation(N).expect("attested").attempt_id;
    assert_eq!(world.dep(N, P).proof, None, "the first run is still queued");

    world.finish(P, &c1).await;
    let dep = world.dep(N, P);
    assert_eq!(dep.state, ReconcileState::None);
    assert_eq!(dep.final_sha, Some(c1.clone()));
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.drain().await;
    let dep = world.dep(N, P);
    assert_eq!(dep.state, ReconcileState::Clean);
    assert_eq!(dep.proof, proof(&c1, &c2));
    let attestation = world.attestation(N).expect("kept");
    assert_eq!(attestation.attempt_id, attempt);
    assert_eq!(world.node(N).reviewed_sha, Some(c2));
    assert_done(&world.mark_done(N).await);
}

/// 5d
#[tokio::test]
async fn local_tip_must_match_evidence() {
    let (world, c1) = World::stacked("pipe-5d", seam(N, &[N_FILE])).await;
    let base = world.base.clone();
    world.evidence(P, &c1, Some(&base)).await;
    world.commit(P, &[(P_FILE, "unverified\n")]);
    assert_eq!(world.gate(P).await, [""; 0]);
    assert_blocked(&world.mark_done(P).await, "local_tip_moved");
    assert!(!world.is_done(P));
    world.git(P, &["reset", "-q", "--hard", &c1]);
    assert_done(&world.mark_done(P).await);

    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.evidence(N, &c2, None).await;
    world.drain().await;
    world.commit(N, &[(N_FILE, "unverified\n")]);
    assert_eq!(world.gate(N).await, [""; 0]);
    assert_blocked(&world.mark_done(N).await, "local_tip_moved");
    assert!(!world.is_done(N));
    world.git(N, &["reset", "-q", "--hard", &c2]);
    assert_done(&world.mark_done(N).await);
}
