//! The three outcomes of the merge-base rule on upstreams that rewrote or reverted what they had marked.

use akort_daemon::plan_engine::pipelining::ReconcileReason;

use crate::support::*;

const OLD_FILE: &str = "src/old.txt";

/// 3c: the upstream dropped a hunk by amending C1 away.
#[tokio::test]
async fn amended() {
    let (world, c1) = World::stacked("pipe-3c", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    write(&world.tree(P), P_FILE, "one\nthree\n");
    world.git(P, &["commit", "-q", "-a", "--amend", "-m", "amended"]);
    let f1 = world.tip(P);
    assert!(!world.contains(&f1, &c1));
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert!(world.contains(&moved, &c2));
    let merged = read(&world.tree(N), P_FILE);
    assert_eq!(merged, "one\nthree\n", "the dropped hunk stays dropped");
}

/// 3d: the lane took a revert of C1's hunk, and the final commit brings that hunk back.
#[tokio::test]
async fn resynced() {
    let (world, c1) = World::stacked("pipe-3d", seam(N, &[N_FILE])).await;
    let c1b = world.commit(P, &[(P_FILE, "one\nthree\n")]);
    world.commit(N, &[(N_FILE, "n\n")]);
    world.git(N, &["merge", "-q", "-m", "resync", &c1b]);
    let f1 = world.commit(P, &[(P_FILE, "one\ntwo\nthree\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert!(world.contains(&moved, &c1));
    let merged = read(&world.tree(N), P_FILE);
    assert_eq!(merged, "one\ntwo\nthree\n", "the restored hunk is not lost");
}

/// 3e: C1 is gone from the final history and both sides hold a side commit that C1 does not.
#[tokio::test]
async fn incomparable_base() {
    let world = World::new("pipe-3e").await;
    let nodes = [seam(P, &[P_FILE, OLD_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    world.run_ready(P).await;
    world.start(P, &world.base).await;
    let c1 = world.commit(P, &[(P_FILE, "one\n"), (OLD_FILE, "old\n")]);
    world.mark(P, &c1).await;
    world.run_ready(N).await;
    world.start(N, &c1).await;

    write(&world.main, "src/side.txt", "side\n");
    git(&world.main, &["add", "-A"]);
    git(&world.main, &["commit", "-q", "-m", "side"]);
    let side = world.tip("main");
    world.git(N, &["merge", "-q", "-m", "side", &side]);
    world.commit(N, &[(N_FILE, "n\n")]);
    world.git(P, &["reset", "-q", "--hard", &side]);
    let f1 = world.commit(P, &[(P_FILE, "one\n")]);
    world.evidence(P, &f1, Some(&side)).await;
    assert_done(&world.mark_done(P).await);

    let before = Checkout::of(&world, N);
    world.drain().await;
    before.assert_unchanged(&world, N);
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::NoSafeBase);
    assert!(refusal.detail.contains(&f1), "{}", refusal.detail);

    world.git(N, &["merge", "-q", "-m", "by hand", &f1]);
    let brought_back = read(&world.tree(N), OLD_FILE);
    assert_eq!(brought_back, "old\n", "the risk the refusal warns about");
    std::fs::remove_file(world.tree(N).join(OLD_FILE)).expect("remove");
    let by_hand = world.commit_tree(N);
    world.reconcile(N).await;
    world.assert_reconciled(N, P, &f1, &by_hand);
    let verified = world.verify(N, &by_hand, None).await;
    assert!(verified.passed, "{verified:?}");
    assert_eq!(verified.manifest.counts.files, 1);
}
