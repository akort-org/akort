use super::*;
use crate::retention::test_support::DAY_MS;

#[tokio::test]
async fn the_maintenance_loop_prunes() {
    let rig = crate::domain_tests::retention_rig(false);
    rig.say(1..12, 10).await;
    let handle = crate::maintenance::spawn_maintenance(
        rig.daemon.clone(),
        VerifyConfig::default(),
        crate::maintenance::MIN_MAINTENANCE_INTERVAL,
    );
    rig.pass(8 * DAY_MS);
    let pruned = async {
        while rig.bounds().pruned_through == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let pruned = tokio::time::timeout(Duration::from_secs(30), pruned).await;
    pruned.expect("pruned within a few ticks");
    rig.daemon.signal_shutdown();
    handle.await.expect("maintenance exits");
}
