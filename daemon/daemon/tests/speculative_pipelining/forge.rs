//! A merge the forge performed is recorded, but it finishes a speculative lane only through the full gate.

use akort_daemon_plan_engine::pr_sync::{ForgeMergeOutcome, ForgePr, ForgePrState};
use akort_proto::v1::{self, LandingStageState as Stage};

use super::roles::{Forge, green};
use super::support::*;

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

/// N finishes on PR 3 while the landing of PR 2 is open; P is ready to be folded.
async fn finished_on_a_follow_up(world: &World, c2: &str) {
    world.link_pr(N, 3).await;
    world.push(3, c2).await;
    world.observe(3, ForgePrState::Merged, c2).await;
    assert_done(&world.mark_done(N).await);
    world.release(P).await;
}

/// PR 1 is green at the same head and sorts before the PR of the old landing.
#[tokio::test]
async fn an_old_landing_never_merges_another_pr_and_holds_back_compaction() {
    let (world, c2) = landing("pipe-5e-compacted").await;
    finished_on_a_follow_up(&world, &c2).await;
    assert_blocked(&world.compact("m1", P).await, "speculative_deps");
    world.link_pr(N, 1).await;
    world.push(1, &c2).await;

    let forge = Forge::default();
    world.drain_forge(&forge).await;
    assert_eq!(forge.merges(), []);
    assert_eq!(world.landing(2, &c2), [Stage::Failed; 3]);
    assert_eq!(queue_state(&world, 2), v1::MergeQueueState::Failed);
    assert_eq!(queue_state(&world, 1), v1::MergeQueueState::NotQueued);
    assert!(world.is_done(N));

    let folded = world.compact("m1", P).await;
    assert_ne!(phase(&folded), "rejected", "{folded}");
    assert_eq!(world.upstream(N, P), None, "nothing is owed any more");
    world.drain_forge(&forge).await;
    assert_eq!(forge.merges(), []);

    for stage in 0..3 {
        world.retry_stage(N, 2, &c2, stage).await;
    }
    world.drain_forge(&forge).await;
    assert_eq!(forge.merges(), [], "a retry is not a landing of PR 1");
    assert_eq!(queue_state(&world, 1), v1::MergeQueueState::NotQueued);
    assert_eq!(world.landing(2, &c2), [Stage::Failed; 3]);
}

/// The forge queued the old merge; it stops waiting on any final answer, and the owner can withdraw an unsent one.
#[tokio::test]
async fn every_landing_ends_and_then_lets_compaction_through() {
    let closed = |c2: &str| Some(green(ForgePrState::Closed, c2));
    let pushed = |_: &str| Some(green(ForgePrState::Open, &"9".repeat(40)));
    let landed = |c2: &str| Some(green(ForgePrState::Merged, c2));
    let gone = |_: &str| None;
    let answers: [fn(&str) -> Option<ForgePr>; 4] = [closed, pushed, landed, gone];
    for (index, answer) in answers.into_iter().enumerate() {
        let (world, c2) = landing(&format!("pipe-5e-queued-{index}")).await;
        let forge = Forge::default();
        let queued = ForgeMergeOutcome::Queued;
        forge.answers.lock().expect("answers").push_back(queued);
        world.drain_forge(&forge).await;
        finished_on_a_follow_up(&world, &c2).await;
        *forge.pull.lock().expect("pull") = Some(green(ForgePrState::Open, &c2));
        world.drain_forge(&forge).await;
        assert_blocked(&world.compact("m1", P).await, "speculative_deps");

        *forge.pull.lock().expect("pull") = answer(&c2);
        world.drain_forge(&forge).await;
        assert_eq!(forge.merges(), [(2, c2.clone())], "asked once, {index}");
        let folded = world.compact("m1", P).await;
        assert_ne!(phase(&folded), "rejected", "{index}: {folded}");
    }

    let (world, c2) = landing("pipe-5e-withdrawn").await;
    finished_on_a_follow_up(&world, &c2).await;
    assert_blocked(&world.compact("m1", P).await, "speculative_deps");
    world.withdraw(2, &c2).await;
    let folded = world.compact("m1", P).await;
    assert_ne!(phase(&folded), "rejected", "{folded}");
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
