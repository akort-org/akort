//! Cached read grants across a restart of the daemon.

use std::sync::Arc;

use super::DaemonHost;
use crate::daemon::AkortDaemon;
use crate::mesh::clock::FakeBootClock;
use crate::mesh::evict_device;
use crate::mesh::read_auth::test_support::*;
use crate::mesh::read_auth::{GatewayRead, sign_cache_read_grant, verify_upstream_grant};
use crate::test_support::TempDir;

async fn gateway_daemon(dir: &TempDir, clock: &Arc<FakeBootClock>) -> Arc<AkortDaemon> {
    let host = DaemonHost::new();
    let core = gateway_daemon_on(&host.host, dir, clock).await;
    host.attach(core).daemon
}

#[tokio::test]
async fn cached_grant_hits_carries_authz_epoch_evicts_and_is_reverified_after_restart() {
    let dir = TempDir::new("read-auth");
    let clock = Arc::new(FakeBootClock::new(T0));
    let daemon = gateway_daemon(&dir, &clock).await;
    let grant = sign_cache_read_grant(&dest_key(), &authorized("a"), 3, T0 as u64).expect("sign");
    let verified = verify_upstream_grant(&daemon, &authorized("a"), &grant)
        .await
        .expect("upstream grant");
    assert_eq!((verified.owner_epoch, verified.authz_epoch), (3, 0));
    let mut forged = grant.clone();
    forged.owner_epoch = 4;
    assert!(
        verify_upstream_grant(&daemon, &authorized("a"), &forged)
            .await
            .is_err()
    );
    cache_row(&daemon, grant.clone()).await;

    let gw = proof("dest", h_cg_tls(1), &[20; 16], "a");
    let GatewayRead::Hit { grant: hit, .. } = gateway(&daemon, &tls(1), Some(&gw), None)
        .await
        .expect("hit")
    else {
        panic!("expected a cache hit");
    };
    assert!(hit.is_current(daemon.mesh(), T0 as u64));
    daemon.mesh().bump_authz_epoch("phone");
    assert!(!hit.is_current(daemon.mesh(), T0 as u64));
    assert!(!hit.is_current(daemon.mesh(), hit.grant_expires_at_ms));

    daemon.shutdown();
    drop(daemon);
    let daemon = gateway_daemon(&dir, &clock).await;
    let gw = proof("dest", h_cg_tls(1), &[21; 16], "a");
    let after_restart = gateway(&daemon, &tls(1), Some(&gw), None)
        .await
        .expect("re-verified hit");
    assert!(matches!(after_restart, GatewayRead::Hit { .. }));
    let other_interest = proof("dest", h_cg_tls(1), &[22; 16], "b");
    assert!(
        gateway(&daemon, &tls(1), Some(&other_interest), None)
            .await
            .is_err()
    );

    daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE peer_snapshot_cache SET grant_signature = zeroblob(64)",
                    [],
                )
                .expect("tamper");
            Ok(())
        })
        .await
        .expect("host")
        .expect("tamper");
    let gw = proof("dest", h_cg_tls(1), &[23; 16], "a");
    let read = gateway(&daemon, &tls(1), Some(&gw), Some(&upstream_proof(3)))
        .await
        .expect("tampered row is a miss");
    assert!(matches!(read, GatewayRead::Upstream { .. }));

    cache_row(&daemon, grant).await;
    let evicted = daemon
        .host(|tx| Ok(evict_device(tx.sql(), "phone").expect("evict")))
        .await
        .expect("host")
        .expect("evict");
    assert_eq!(evicted, 1);
    let gw = proof("dest", h_cg_tls(1), &[24; 16], "a");
    assert!(gateway(&daemon, &tls(1), Some(&gw), None).await.is_err());
}
