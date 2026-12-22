//! A merge the forge performed is recorded, but it finishes a speculative lane only through the full gate.

use akort_daemon::pr_sync::{ForgeMergeOutcome, ForgePrState};
use akort_daemon::v1::{self, LandingStageState as Stage};

use crate::roles::{Forge, green};
use crate::support::*;

/// N is clean, approved at C2 on PR 2, and its landing is accepted but not yet driven.
async fn landing(name: &str) -> (World, String) {
    let (world, c1) = World::stacked(name, lane(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    world.evidence(N, &c2, None).await;
    world.drain().await;
    world.finish(P, &c1).await;
    let landing = world.land(N, &c2).await;
    assert_eq!(phase(&landing), "accepted", "{landing}");
    (world, c2)
}

fn queue_state(world: &World, number: u64) -> v1::MergeQueueState {
    let id = format!("pr-{REPO}-{number}");
    let state = world.daemon.read(|s| {
        let pr = s.get::<v1::PullRequest>(&id).expect("linked PR");
        pr.queue_state.expect("queue state")
    });
    v1::MergeQueueState::try_from(state).expect("known state")
}

/// Adapts the lane to the bumped contract and lands it through a second PR.
async fn land_a_follow_up(world: &World) {
    world.drain().await;
    let c3 = world.commit(N, &[(N_FILE, "for v2\n")]);
    world.reconcile(N).await;
    world.link_pr(N, 3).await;
    world.push(3, &c3).await;
    world.evidence(N, &c3, None).await;
    world.drain().await;
    assert_eq!(world.gate(N).await, [""; 0]);
    world.land_now(N, 3, &c3).await;
}

/// 5a
#[tokio::test]
async fn external_merge_keeps_the_lane_open() {
    let (world, c2) = landing("pipe-5a").await;
    world.publish(P, 1).await;
    world.observe(2, ForgePrState::Merged, &c2).await;
    let forge = Forge::default();
    world.drain_forge(&forge).await;
    let recorded = [Stage::Succeeded, Stage::Succeeded, Stage::Failed];
    assert_eq!(world.landing(2, &c2), recorded);
    assert_eq!(queue_state(&world, 2), v1::MergeQueueState::Merged);
    assert!(!world.is_done(N));
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.retry_stage(N, 2, &c2, 2).await;
    world.drain_forge(&forge).await;
    assert_eq!(world.landing(2, &c2), recorded, "the bump is still open");
    assert!(!world.is_done(N));
    assert!(forge.merges().is_empty());
    land_a_follow_up(&world).await;
}

/// 5b
#[tokio::test]
async fn bump_while_queued_keeps_the_lane_open() {
    let (world, c2) = landing("pipe-5b").await;
    let forge = Forge::default();
    let queued = ForgeMergeOutcome::Queued;
    forge.answers.lock().expect("answers").push_back(queued);
    world.drain_forge(&forge).await;
    assert_eq!(queue_state(&world, 2), v1::MergeQueueState::Queued);
    world.publish(P, 1).await;
    *forge.pull.lock().expect("pull") = Some(green(ForgePrState::Merged, &c2));
    world.drain_forge(&forge).await;
    assert_eq!(forge.merges(), [(2, c2.clone())]);
    let recorded = [Stage::Succeeded, Stage::Succeeded, Stage::Failed];
    assert_eq!(world.landing(2, &c2), recorded);
    assert_eq!(queue_state(&world, 2), v1::MergeQueueState::Merged);
    assert!(!world.is_done(N));
    land_a_follow_up(&world).await;
}

/// N's old landing outlives N, which finished on a follow-up PR, and the compaction of what N owed.
#[tokio::test]
async fn compaction_never_revives_a_superseded_landing() {
    let (world, c2) = landing("pipe-5e-compacted").await;
    world.link_pr(N, 3).await;
    world.push(3, &c2).await;
    world.observe(3, ForgePrState::Merged, &c2).await;
    assert_done(&world.mark_done(N).await);
    world.release(P).await;
    let folded = world.compact("m1", P).await;
    assert_ne!(phase(&folded), "rejected", "{folded}");
    assert_eq!(world.upstream(N, P), None, "nothing is owed any more");
    let forge = Forge::default();
    world.drain_forge(&forge).await;
    assert_eq!(forge.merges(), []);
    assert_eq!(world.landing(2, &c2), [Stage::Failed; 3]);
    assert_eq!(queue_state(&world, 2), v1::MergeQueueState::Failed);
    assert!(world.is_done(N));
}

/// 5e
#[tokio::test]
async fn superseded_pr_cannot_finish_the_lane() {
    let (world, c2) = landing("pipe-5e").await;
    world.observe(2, ForgePrState::Merged, &c2).await;
    world.link_pr(N, 3).await;
    world.push(3, &c2).await;
    let forge = Forge::default();
    let superseded = || {
        let [_, merge, cleanup] = world.landing(2, &c2);
        assert_eq!((merge, cleanup), (Stage::Succeeded, Stage::Failed));
        assert!(forge.merges().is_empty(), "it never calls the forge");
        assert!(!world.is_done(N));
    };
    world.drain_forge(&forge).await;
    superseded();
    world.retry_stage(N, 2, &c2, 2).await;
    world.drain_forge(&forge).await;
    superseded();
    world.land_now(N, 3, &c2).await;
}
