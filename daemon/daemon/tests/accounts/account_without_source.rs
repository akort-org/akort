//! A routable account whose `account_sources` row is missing is never picked.

use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;

use crate::account_pool_routing::{drain_seeded_claude, spawn_probe_receipt};
use crate::common::{self, TestDir, clock};

const BARE: &str = "claude-bare";

async fn picked(daemon: &AkortDaemon) -> Option<String> {
    let agent = spawn_probe_receipt(daemon).await.result?;
    daemon.read(|state| {
        let pin = state.get::<v1::Pin>(&agent.id)?;
        Some(pin.account_key.clone())
    })
}

#[tokio::test]
async fn an_account_is_picked_only_once_it_has_a_source() {
    let dir = TestDir::new("account-without-source");
    let daemon = common::open_seeded(&dir, clock());
    common::install_probe_policy(&daemon).await;
    daemon
        .host(|tx| {
            let mut bare = tx
                .get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX)
                .cloned()
                .expect("claude account");
            bare.r#ref = Some(tx.make_ref("accounts", BARE, 1));
            tx.put(bare);
            let meta = tx.internal_ref().accounts[ids::ACCOUNT_CLAUDE_MAX].clone();
            tx.internal().accounts.insert(BARE.into(), meta);
            Ok(())
        })
        .await
        .expect("host")
        .expect("put an account without a source");
    drain_seeded_claude(&daemon).await;

    // The probe policy's chain goes on to Codex.
    assert_eq!(picked(&daemon).await.as_deref(), Some(ids::ACCOUNT_NORTH));

    daemon
        .host(|tx| {
            register_source(tx, "claude", BARE, "Bare", 0, SourceBinding::OwnHome).expect("source");
            Ok(())
        })
        .await
        .expect("host")
        .expect("register the source");
    assert_eq!(picked(&daemon).await.as_deref(), Some(BARE));
    daemon.shutdown();
}
