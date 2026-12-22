//! PRs linked before the daemon recorded their order: the one that lands the lane is known, or asked for, never guessed.

use akort_daemon::pr_sync::{self, ForgeCheck, ForgePr, ForgePrState};
use akort_daemon::v1::CheckStatus;

use crate::roles::green;
use crate::support::*;

const UNKNOWN: &str = "current_pr_unknown";

/// What the forge reports for PR 248 at `head` while its CI is red.
async fn observe_red(world: &World, state: ForgePrState, head: &str) {
    let seen = ForgePr {
        checks: Ok(vec![ForgeCheck {
            name: "build".to_owned(),
            status: CheckStatus::Failure,
        }]),
        ..green(state, head)
    };
    let id = format!("pr-{REPO}-248");
    let observed = within(pr_sync::observe(&world.daemon, &id, &seen)).await;
    observed.expect("observe");
}

/// An idle lane with all its evidence at C2 and two PRs there, #249 then #248, as an older daemon left it.
/// After the restart it gains the edge `P -> N`, and P is marked at C1, which the lane contains.
async fn upgraded(
    name: &str,
    first: ForgePrState,
    second: ForgePrState,
) -> (World, String, String) {
    let mut world = World::new(name).await;
    let tree = world.tree(P);
    let shown = tree.to_str().expect("utf8").to_owned();
    let base = world.base.clone();
    git(
        &world.main,
        &["worktree", "add", "-q", "-b", P, &shown, &base],
    );
    let c1 = world.commit(P, &[(P_FILE, "one\n")]);
    world.dag(&[lane(N, &[N_FILE])], &[]).await;
    world.start(N, &c1).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 249).await;
    world.push(249, &c2).await;
    world.evidence(N, &c2, Some(&c1)).await;
    world.observe(249, first, &c2).await;
    world.link_pr(N, 248).await;
    observe_red(&world, second, &c2).await;
    world.tx(|tx| tx.internal().lane_pr_order.clear()).await;
    world.restart();
    world.dag(&[seam(P, &[P_FILE])], &[code_ready(P, N)]).await;
    world.edit(P, "worktree", &shown).await;
    world.run_ready(P).await;
    world.mark(P, &c1).await;
    (world, c1, c2)
}

/// N launches on P's mark, P finishes there, and every reconcile run is done.
async fn settle(world: &World, c1: &str) {
    world.run_ready(N).await;
    world.drain().await;
    world.finish(P, c1).await;
    world.drain().await;
}

/// Every way to judge or finish the lane is refused for the same reason.
async fn assert_unknown(world: &World, c1: &str, c2: &str) {
    assert!(world.gate(N).await.contains(&UNKNOWN.to_owned()));
    assert_blocked(&world.mark_done(N).await, UNKNOWN);
    assert_blocked(&world.land(N, c2).await, UNKNOWN);
    assert_blocked(&world.try_verify(N, c2, Some(c1)).await, UNKNOWN);
    assert!(!world.is_done(N));
}

#[tokio::test]
async fn two_merged_prs_wait_for_a_relink_across_a_restart() {
    let merged = ForgePrState::Merged;
    let (mut world, c1, c2) = upgraded("pipe-pr-merged", merged, merged).await;
    assert_unknown(&world, &c1, &c2).await;
    settle(&world, &c1).await;
    assert_unknown(&world, &c1, &c2).await;
    world.restart();
    assert_unknown(&world, &c1, &c2).await;

    world.link_pr(N, 248).await;
    assert_eq!(world.gate(N).await, ["check_failed"], "248 was chosen");
    world.restart();
    assert_blocked(&world.mark_done(N).await, "lane_blockers");
    world.observe(248, merged, &c2).await;
    assert_done(&world.mark_done(N).await);
}

#[tokio::test]
async fn two_open_prs_wait_for_a_relink_and_the_chosen_one_lands() {
    let open = ForgePrState::Open;
    let (world, c1, c2) = upgraded("pipe-pr-two-open", open, open).await;
    settle(&world, &c1).await;
    assert_unknown(&world, &c1, &c2).await;
    world.push(248, &c2).await;
    assert_unknown(&world, &c1, &c2).await;
    world.link_pr(N, 248).await;
    assert_eq!(world.gate(N).await, [""; 0]);
    world.link_pr(N, 249).await;
    world.land_now(N, 248, &c2).await;
}

/// The two PRs merge in either order as the sync sees it; neither view of them picks one.
#[tokio::test]
async fn merges_seen_in_either_order_leave_the_choice_to_a_relink() {
    let (open, merged) = (ForgePrState::Open, ForgePrState::Merged);
    for (name, first, second) in [
        ("pipe-pr-follow-up-last", merged, open),
        ("pipe-pr-follow-up-first", open, merged),
    ] {
        let (world, c1, c2) = upgraded(name, first, second).await;
        settle(&world, &c1).await;
        assert_unknown(&world, &c1, &c2).await;
        if first == open {
            world.observe(249, merged, &c2).await;
        } else {
            observe_red(&world, merged, &c2).await;
        }
        assert_unknown(&world, &c1, &c2).await;

        world.link_pr(N, 248).await;
        assert_eq!(world.gate(N).await, ["check_failed"], "the CI of 248");
        assert_blocked(&world.mark_done(N).await, "lane_blockers");
        world.observe(248, merged, &c2).await;
        assert_done(&world.mark_done(N).await);
    }
}
