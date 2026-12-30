use std::time::Instant;

use super::*;
use crate::maintenance::{MIN_MAINTENANCE_INTERVAL, spawn_with_retention};
use crate::retention::test_support::fast_retention;

#[tokio::test]
async fn a_log_growing_faster_than_one_pass_deletes_comes_back_under_its_cap_and_stays() {
    const PASS_ROWS: u64 = 8;
    const BURST: u64 = 25;
    let rig = crate::domain_tests::retention_rig(false);
    rig.say(0..BURST, 100).await;
    let cap = rig.logged_bytes();
    rig.say(BURST..400, 100).await;
    let started = Instant::now();
    let handle = spawn_with_retention(
        rig.daemon.clone(),
        VerifyConfig::default(),
        MIN_MAINTENANCE_INTERVAL,
        fast_retention(&rig.daemon, cap, PASS_ROWS),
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
