use std::time::Instant;

use super::*;
use crate::maintenance::{MIN_MAINTENANCE_INTERVAL, spawn_with_retention};
use crate::plan_engine::verify::VerifyConfig;
use crate::storage::Removed;

/// SPEC section 3: 100 agents, each rewriting a 4 KiB segment 4 times a second.
const SPEC_EVENTS_PER_S: f64 = 400.0;
const SPEC_TEXT_BYTES: f64 = 4_096.0;
/// Ids, wrapping and scope logged with each segment.
const EVENT_OVERHEAD_BYTES: f64 = 512.0;
/// Twice the slowest batch of the production bounds that `measure` has printed.
const BATCH_S: f64 = 0.050;

#[test]
fn passes_delete_at_least_twice_the_spec_load_at_any_maintenance_interval() {
    let prune = LIMITS.prune;
    let batch_events = (prune.batch_rows as f64)
        .min(prune.batch_bytes as f64 / (SPEC_TEXT_BYTES + EVENT_OVERHEAD_BYTES));
    let batches = f64::from(LIMITS.pass_batches);
    let pass_s = batches * (BATCH_S + LIMITS.pause.as_secs_f64());
    let events_per_s = batches * batch_events / (pass_s + LIMITS.follow_up.as_secs_f64());
    assert!(events_per_s >= 2.0 * SPEC_EVENTS_PER_S, "{events_per_s}");
    assert!(
        pass_s <= 5.0,
        "other maintenance waits {pass_s} s for a pass"
    );
}

#[tokio::test]
async fn a_pass_follows_soon_while_events_are_due_and_at_the_cap_but_not_after_a_failure() {
    let rig = Rig::open(false);
    let retention = Retention::new(&rig.daemon);
    let one = Removed { rows: 1, bytes: 1 };
    let next = |pruned: Pruned| retention.next_pass(&pruned);
    let idle = Pruned::default();
    assert_eq!(next(idle), None);
    assert_eq!(next(Pruned { aged: one, ..idle }), None);
    let at_cap = Pruned {
        oversize: one,
        ..idle
    };
    assert_eq!(next(at_cap), Some(LIMITS.at_cap));
    let due = Pruned {
        more: true,
        ..at_cap
    };
    assert_eq!(next(due), Some(LIMITS.follow_up));
    assert_eq!(
        next(Pruned {
            failed: true,
            ..due
        }),
        None
    );
}

#[tokio::test]
async fn a_log_growing_faster_than_one_pass_deletes_comes_back_under_its_cap_and_stays() {
    const PASS_ROWS: u64 = 8;
    const BURST: u64 = 25;
    let rig = Rig::open(false);
    rig.say(0..BURST, 100).await;
    let cap = rig.logged_bytes();
    rig.say(BURST..400, 100).await;
    let fast = Limits {
        prune: PruneLimits {
            max_logged_bytes: cap,
            batch_rows: PASS_ROWS / 2,
            ..KEEP
        },
        pass_batches: 2,
        pause: Duration::from_millis(1),
        follow_up: Duration::from_millis(5),
        at_cap: Duration::from_millis(20),
    };
    let started = Instant::now();
    let handle = spawn_with_retention(
        rig.daemon.clone(),
        VerifyConfig::default(),
        MIN_MAINTENANCE_INTERVAL,
        Retention::with_limits(&rig.daemon, fast),
    );
    let back_under = async || {
        let under = async {
            while rig.logged_bytes() > cap {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let under = tokio::time::timeout(Duration::from_secs(30), under).await;
        under.expect("back under the cap");
    };
    back_under().await;
    for burst in 0..12 {
        let first = 400 + burst * BURST;
        rig.say(first..first + BURST, 100).await;
        back_under().await;
    }
    let deleted = rig.bounds().pruned_through;
    let ticks = started.elapsed().as_secs() + 1;
    assert!(
        deleted > ticks * PASS_ROWS,
        "{deleted} events in {ticks} ticks took more than one pass each"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.logged_bytes() <= cap, "and it stays there");
    rig.daemon.signal_shutdown();
    handle.await.expect("maintenance exits");
}
