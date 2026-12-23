//! What a lane is verified against once upstream changes were merged under it.

use akort_daemon::plan_engine::pipelining::ReconcileBaseline;
use serde_json::json;

use crate::support::*;

fn stored(world: &World) -> Option<ReconcileBaseline> {
    world
        .daemon
        .read(|s| s.internal.pipelining.baselines.get(N).cloned())
}

fn baseline_of(world: &World) -> String {
    world.attestation(N).expect("attested").baseline_id
}

/// 3h
#[tokio::test]
async fn baseline_default_and_caller_choice() {
    let (world, c1) = World::stacked("pipe-3h", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    assert!(world.verify(N, &c2, None).await.passed);
    assert_eq!(baseline_of(&world), c1);
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let moved = world.clean_tip(N);
    assert!(world.verify(N, &moved, None).await.passed);
    assert_eq!(baseline_of(&world), f1);

    write(&world.main, "src/main.txt", "main\n");
    git(&world.main, &["add", "-A"]);
    git(&world.main, &["commit", "-q", "-m", "main moves on"]);
    let main = world.tip("main");
    world.git(N, &["merge", "-q", "-m", "take main", &main]);
    let tip = world.clean_tip(N);
    let own = world.verify(N, &tip, None).await;
    assert!(!own.passed, "main's file is not the lane's");
    let tree = git(&world.main, &["merge-tree", "--write-tree", &f1, &main]);
    let args = ["commit-tree", &tree, "-p", &f1, "-p", &main, "-m", "both"];
    let both = git(&world.main, &args);
    world.evidence(N, &tip, Some(&both)).await;
    assert_eq!(baseline_of(&world), both);
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}

/// 3i
#[tokio::test]
async fn adopted_baseline_absorbs_upstream() {
    for has_c1 in [true, false] {
        let world = World::new("pipe-3i").await;
        let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
        world.dag(&nodes, &[code_ready(P, N)]).await;
        let c1 = world.open_upstream(P, P_FILE).await;
        let from = if has_c1 { &c1 } else { &world.base };
        world.start(N, from).await;
        let adopted_at = world.commit(N, &[(N_FILE, "before\n")]);
        world.adopt(N, &adopted_at).await;
        assert_eq!(world.dep(N, P).base_sha, c1, "adoption records the dep");
        if !has_c1 {
            world.git(N, &["merge", "-q", "-m", "take upstream", &c1]);
        }
        world.commit(N, &[(N_FILE, "before\nafter\n")]);
        let f1 = world.commit(P, &[(P_FILE, "final\n")]);
        world.finish(P, &f1).await;
        world.drain().await;
        let moved = world.clean_tip(N);
        world.assert_reconciled(N, P, &f1, &moved);

        let built = stored(&world).expect("baseline").sha;
        let parents = world.git(N, &["show", "-s", "--format=%P", &built]);
        assert_eq!(parents, format!("{adopted_at} {f1}"), "has C1: {has_c1}");
        git(&world.main, &["gc", "-q", "--prune=now"]);
        world.git(N, &["cat-file", "-e", &format!("{built}^{{commit}}")]);

        for other in [&adopted_at, &c1, &f1] {
            let refused = world.try_verify(N, &moved, Some(other)).await;
            assert_eq!(phase(&refused), "rejected", "{refused}");
            assert_eq!(refused["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT");
        }
        let verified = world.verify(N, &moved, None).await;
        assert!(verified.passed, "has C1: {has_c1}: {verified:?}");
        assert_eq!(baseline_of(&world), built);
        assert_eq!(verified.manifest.counts.files, 1, "nothing of upstream's");

        let strayed = world.commit(N, &[("src/other.txt", "not mine\n")]);
        let refused = world.verify(N, &strayed, None).await;
        assert!(!refused.passed);
        let reason = refused.reason.expect("reason");
        assert_eq!(reason, "OUT_OF_SCOPE:src/other.txt");
        world.git(N, &["reset", "-q", "--hard", &moved]);
        world.evidence(N, &moved, None).await;
        world.drain().await;
        assert_done(&world.mark_done(N).await);
    }
}

const BOTH_TXT: &str = "src/both.txt";
const BOTH_BIN: &str = "src/both.bin";

/// 3j
#[tokio::test]
async fn baseline_conflicts_need_ownership() {
    const Q: &str = "q";
    let world = World::new("pipe-3j").await;
    let nodes = [
        seam(P, &[P_FILE, BOTH_TXT, BOTH_BIN]),
        seam(Q, &["src/q.txt", BOTH_TXT, BOTH_BIN]),
        seam(N, &[N_FILE]),
    ];
    let edges = [Edge(P, Q, None), code_ready(P, N), code_ready(Q, N)];
    world.dag(&nodes, &edges).await;
    let c1p = world.open_upstream(P, P_FILE).await;
    world.start(Q, &world.base).await;
    let c1q = world.commit(Q, &[("src/q.txt", "q\n")]);
    world.mark(Q, &c1q).await;
    world.run_ready(N).await;
    assert!(world.running(N));
    world.start(N, &c1p).await;
    world.git(N, &["merge", "-q", "-m", "join", &c1q]);
    world.commit(N, &[(N_FILE, "n\n")]);

    let final_of = |id: &str| {
        write(&world.tree(id), BOTH_TXT, format!("{id}\n"));
        write(
            &world.tree(id),
            BOTH_BIN,
            [b"\0bin\0", id.as_bytes()].concat(),
        );
        world.commit_tree(id)
    };
    let (f1p, f1q) = (final_of(P), final_of(Q));
    world.finish(P, &f1p).await;
    world.release(P).await;
    world.finish(Q, &f1q).await;
    world.release(Q).await;

    world.git(N, &["merge", "-q", "-m", "take p", &f1p]);
    let merge = try_git(&world.tree(N), &["merge", "-q", "--no-commit", &f1q]);
    assert!(!merge.status.success(), "the finals conflict");
    world.git(N, &["checkout", "--ours", BOTH_BIN]);
    write(&world.tree(N), BOTH_TXT, "p\nq\n");
    let tip = world.commit_tree(N);
    world.reconcile(N).await;
    world.assert_reconciled(N, P, &f1p, &tip);
    world.assert_reconciled(N, Q, &f1q, &tip);
    let conflicts = stored(&world).expect("baseline").conflicts;
    assert_eq!(conflicts, [BOTH_BIN, BOTH_TXT]);

    for path in [BOTH_BIN, BOTH_TXT] {
        let refused = world.verify(N, &tip, None).await;
        assert!(!refused.passed);
        assert_eq!(refused.reason, Some(format!("OUT_OF_SCOPE:{path}")));
        let args = json!({
            "action": "grant", "node_id": N, "paths": [path],
            "ownership_version": world.node(N).ownership_version,
        });
        world.file_grant(args).await;
    }
    world.evidence(N, &tip, None).await;
    world.drain().await;
    assert_done(&world.mark_done(N).await);
}

/// 3k: settling moves the baseline under an attestation whose head stays where it is.
#[tokio::test]
async fn new_baseline_retires_same_head_evidence() {
    let world = World::new("pipe-3k").await;
    let nodes = [seam(P, &[P_FILE]), seam(N, &[N_FILE])];
    world.dag(&nodes, &[code_ready(P, N)]).await;
    let c1 = world.open_upstream(P, P_FILE).await;
    world.start(N, &c1).await;
    world.adopt(N, &c1).await;
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.git(N, &["merge", "-q", "--no-ff", "-m", "by hand", &f1]);
    let reverted = [(P_FILE, "one\ntwo\nthree\n"), (N_FILE, "n\n")];
    let head = world.commit(N, &reverted);
    world.evidence(N, &head, None).await;
    assert_eq!(baseline_of(&world), c1, "the revert hides from C1");
    world.drain().await;
    let before = world.node(N);

    world.finish(P, &f1).await;
    world.drain().await;
    world.assert_reconciled(N, P, &f1, &head);
    assert_eq!(stored(&world).expect("baseline").sha, f1);
    assert_eq!(world.attestation(N), None);
    let node = world.node(N);
    assert!(node.evidence_revision > before.evidence_revision);
    assert_eq!(
        (node.verdict, node.reviewed_sha),
        (before.verdict, before.reviewed_sha)
    );
    assert!(
        world
            .gate(N)
            .await
            .contains(&"verification_missing".to_owned())
    );
    assert_blocked(&world.mark_done(N).await, "lane_blockers");

    let again = world.verify(N, &head, None).await;
    assert!(!again.passed);
    assert_eq!(again.reason, Some(format!("OUT_OF_SCOPE:{P_FILE}")));
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
}
