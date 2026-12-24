use super::*;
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
