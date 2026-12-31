use akort_proto::{REFUSAL_METADATA_KEY, REFUSAL_OWNER_ONLY, v1};
use tonic::{Code, Status};

use crate::daemon::AkortDaemon;
use crate::daemon::test_support::TempDir;
use crate::daemon::test_support::revoked_reads::{phone, set_revoked};

async fn refusal(daemon: &AkortDaemon) -> Status {
    daemon
        .read_update_status(&phone(), v1::GetUpdateStatusRequest::default())
        .await
        .expect_err("a paired device may not read update status")
}

#[tokio::test]
async fn only_the_owner_only_refusal_of_a_paired_device_is_marked() {
    let dir = TempDir::new("owner-only-refusal");
    let daemon = crate::domain_tests::open_seeded(&dir);

    let paired = refusal(&daemon).await;
    assert_eq!(paired.code(), Code::PermissionDenied);
    let marker = paired.metadata().get(REFUSAL_METADATA_KEY);
    assert_eq!(marker.expect("marked"), REFUSAL_OWNER_ONLY);

    daemon
        .host(|tx| {
            set_revoked(tx, true);
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoked");
    let revoked = refusal(&daemon).await;
    assert_eq!(revoked.code(), Code::PermissionDenied);
    assert_eq!(revoked.message(), "device revoked");
    assert!(revoked.metadata().get(REFUSAL_METADATA_KEY).is_none());
    daemon.shutdown();
}
