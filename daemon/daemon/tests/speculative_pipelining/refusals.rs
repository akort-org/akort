//! Acceptance group 4a: a lane the daemon cannot move is left exactly as it was, with the reason on record.

use akort_daemon::plan_engine::pipelining::{NeedsReconcile, ReconcileReason};

use crate::support::*;

/// 4a, acceptance group 4a.
#[tokio::test]
async fn same_line_conflict_names_the_path() {
    let world = World::new("pipe-4a").await;
    let nodes = [lane(P, &[P_FILE]), lane(N, &[N_FILE, P_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.run_ready(N).await;
    world.start(N, &c1).await;
    let own = [(N_FILE, "n\n"), (P_FILE, "one\nlane\nthree\n")];
    let c2 = world.commit(N, &own);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    let f1 = world.commit(P, &[(P_FILE, "one\nfinal\nthree\n")]);
    let base = world.base.clone();
    world.link_pr(P, 1).await;
    world.push(1, &f1).await;
    world.evidence(P, &f1, Some(&base)).await;
    world.land_now(P, 1, &f1).await;

    let before = Checkout::of(&world, N);
    world.drain().await;
    before.assert_unchanged(&world, N);
    assert_eq!(world.clean_tip(N), c2);
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::Conflict);
    assert_eq!(
        (refusal.paths, refusal.paths_total),
        (vec![P_FILE.to_owned()], 1)
    );
    let gate = world.gate(N).await;
    assert!(
        gate.contains(&"speculative_needs_reconcile".to_owned()),
        "{gate:?}"
    );
    assert_blocked(&world.land(N, &c2).await, "lane_blockers");

    let merge = try_git(&world.tree(N), &["merge", "-q", &f1]);
    assert!(!merge.status.success());
    let by_hand = world.commit(N, &[(P_FILE, "one\nfinal and lane\nthree\n")]);
    world.reconcile(N).await;
    world.assert_reconciled(N, P, &f1, &by_hand);
    assert_blocked(&world.land(N, &by_hand).await, "lane_blockers");
    world.push(2, &by_hand).await;
    world.evidence(N, &by_hand, None).await;
    world.drain().await;
    world.land_now(N, 2, &by_hand).await;
}

const LOG: &str = "src/out.log";

/// Reruns the reconcile and checks that it changed nothing in the worktree.
async fn refused(world: &World, reason: ReconcileReason, paths: &[&str]) -> NeedsReconcile {
    let before = Checkout::of(world, N);
    world.reconcile(N).await;
    before.assert_unchanged(world, N);
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, reason, "{}", refusal.detail);
    assert_eq!(refusal.paths, paths);
    assert_eq!(refusal.paths_total, paths.len() as u64);
    assert!(!refusal.detail.is_empty());
    let open = world.daemon.read(|s| s.internal.pipelining.moves.len());
    assert_eq!(open, 0, "no move is left open");
    let gate = world.gate(N).await;
    assert!(
        gate.contains(&"speculative_needs_reconcile".to_owned()),
        "{gate:?}"
    );
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    refusal
}

/// 4d
#[tokio::test]
async fn refusals_are_loud() {
    let world = World::new("pipe-4d").await;
    let nodes = [seam(P, &[P_FILE, LOG]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.run_ready(N).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    write(&world.tree(P), LOG, "theirs\n");
    world.git(P, &["add", "-f", LOG]);
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    let tree = world.tree(N);

    write(&tree, N_FILE, "uncommitted\n");
    refused(&world, ReconcileReason::WorktreeDirty, &[N_FILE]).await;
    world.git(N, &["checkout", "-q", "--", N_FILE]);

    write(&tree, "src/new.txt", "untracked\n");
    refused(&world, ReconcileReason::WorktreeDirty, &["src/new.txt"]).await;
    std::fs::remove_file(tree.join("src/new.txt")).expect("remove");

    write(&tree, LOG, "mine\n");
    refused(&world, ReconcileReason::WorktreeCollision, &[LOG]).await;
    assert_eq!(read(&tree, LOG), "mine\n");
    std::fs::remove_file(tree.join(LOG)).expect("remove");

    world.git(N, &["checkout", "-q", "--detach"]);
    refused(&world, ReconcileReason::WorktreeDetached, &[]).await;
    world.git(N, &["checkout", "-q", N]);

    let nowhere = world.dir.path().join("nowhere");
    world.edit(N, "worktree", shown(&nowhere)).await;
    let refusal = refused(&world, ReconcileReason::WorktreeUnresolved, &[]).await;
    assert!(
        refusal.detail.contains(shown(&nowhere)),
        "{}",
        refusal.detail
    );
    world.edit(N, "worktree", shown(&tree)).await;

    assert_eq!(world.clean_tip(N), c2);
    world.reconcile(N).await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert_eq!(read(&tree, LOG), "theirs\n");
}
