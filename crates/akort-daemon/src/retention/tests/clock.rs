use super::*;

const MONTH_MS: i64 = 30 * DAY_MS;

#[tokio::test]
async fn a_clock_set_forward_ages_nothing_and_passing_time_still_does() {
    let rig = Rig::open(false);
    let mut retention = Retention::with_limits(&rig.daemon, limits(LIMITS.prune));
    rig.say(1..5, 10).await;
    let before = rig.log();
    rig.set_wall(MONTH_MS);
    for _ in 0..3 {
        retention.pass(&rig.daemon).await;
        rig.pass(DAY_MS);
    }
    assert_eq!(rig.log(), before, "3 days old, though the clock says 33");
    rig.pass(4 * DAY_MS + 1);
    let pruned = retention.pass(&rig.daemon).await;
    assert_eq!(pruned.aged.rows, before.len() as u64 - 1);
}

#[tokio::test]
async fn events_dated_while_the_clock_was_set_back_are_not_old_once_it_is_corrected() {
    let rig = Rig::open(false);
    let mut retention = Retention::with_limits(&rig.daemon, limits(LIMITS.prune));
    let dated_right = rig.daemon.head();
    rig.set_wall(-MONTH_MS);
    rig.say(1..6, 10).await;
    rig.prune_through(dated_right).await;
    retention.pass(&rig.daemon).await;
    let before = rig.log();
    rig.set_wall(MONTH_MS);
    rig.pass(DAY_MS);
    assert_eq!(retention.pass(&rig.daemon).await.aged.rows, 0);
    assert_eq!(rig.log(), before);
    rig.pass(6 * DAY_MS + 1);
    let pruned = retention.pass(&rig.daemon).await;
    assert_eq!(pruned.aged.rows, before.len() as u64 - 1, "7 days passed");
}

#[tokio::test]
async fn events_dated_in_the_future_are_kept_by_age_but_not_by_size() {
    let rig = Rig::open(false);
    let mut retention = Retention::with_limits(&rig.daemon, limits(LIMITS.prune));
    rig.set_wall(MONTH_MS);
    rig.say(1..5, 10).await;
    rig.set_wall(-MONTH_MS);
    rig.pass(8 * DAY_MS);
    let future = rig.cursors().len();
    retention.pass(&rig.daemon).await;
    let kept = rig.log();
    assert!(
        kept.len() >= 4 && kept.len() < future,
        "only what was dated before the step ages"
    );
    let cap = PruneLimits {
        max_logged_bytes: 0,
        ..LIMITS.prune
    };
    rig.prune_pass(limits(cap)).await;
    assert_eq!(rig.log(), kept[kept.len() - 1..]);
}
