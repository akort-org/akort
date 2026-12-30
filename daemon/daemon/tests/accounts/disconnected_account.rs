//! Disconnect is the owner's decision: no edit of the account source takes it back.

use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use v1::AccountLifecycleStatus as Status;

use crate::account_pool_routing::{
    account, add_source, list_sources, listed, status_of, wire_local, wire_meta,
};
use crate::common::{self, TestDir, clock, owner};

const ACCOUNT: &str = "src-sticky";

async fn update(daemon: &AkortDaemon, edit: impl FnOnce(&mut v1::AccountSource)) {
    let mut source = listed(&list_sources(daemon).await, ACCOUNT).clone();
    edit(&mut source);
    let request = v1::UpdateAccountSourceRequest {
        meta: wire_meta(),
        source: Some(source),
    };
    let receipt = daemon.submit(&owner(), request).await.expect("update");
    common::assert_accepted(&receipt);
}

fn assert_disconnected(daemon: &AkortDaemon, after: &str) {
    let account = account(daemon, ACCOUNT).expect("account");
    assert_eq!(
        status_of(&account),
        Some(Status::AccountStatusDisconnected),
        "after {after}"
    );
}

#[tokio::test]
async fn a_disconnected_account_stays_so_through_relabel_reorder_off_and_on() {
    let dir = TestDir::new("disconnected-sticky");
    let daemon = common::open_seeded(&dir, clock());
    let source = wire_local(dir.path(), ACCOUNT, "up-sticky", 0, "Work");
    common::assert_accepted(&add_source(&daemon, source).await);
    let disconnect = v1::SetAccountStatusRequest {
        idempotency_key: common::rid(),
        harness_id: ids::HARNESS_CLAUDE.into(),
        account_id: ACCOUNT.into(),
        status: Some(Status::AccountStatusDisconnected as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
    };
    let receipt = daemon.submit(&owner(), disconnect).await;
    common::assert_accepted(&receipt.expect("disconnect"));
    assert_disconnected(&daemon, "disconnect");

    update(&daemon, |source| source.label = "Renamed".into()).await;
    assert_eq!(account(&daemon, ACCOUNT).expect("account").label, "Renamed");
    assert_disconnected(&daemon, "relabel");

    let mut source_ids: Vec<String> = list_sources(&daemon)
        .await
        .into_iter()
        .filter(|source| source.harness_key == "claude")
        .map(|source| source.r#ref.expect("ref").id)
        .collect();
    source_ids.reverse();
    let reorder = v1::ReorderAccountSourcesRequest {
        meta: wire_meta(),
        harness_key: "claude".into(),
        source_ids,
    };
    let receipt = daemon.submit(&owner(), reorder).await.expect("reorder");
    common::assert_accepted(&receipt);
    assert_ne!(listed(&list_sources(&daemon).await, ACCOUNT).priority, 0);
    assert_disconnected(&daemon, "reorder");

    update(&daemon, |source| source.enabled = false).await;
    assert_disconnected(&daemon, "off");
    update(&daemon, |source| source.enabled = true).await;
    assert!(listed(&list_sources(&daemon).await, ACCOUNT).enabled);
    assert_disconnected(&daemon, "on");
    daemon.shutdown();
}
