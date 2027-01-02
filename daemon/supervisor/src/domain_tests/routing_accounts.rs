use std::sync::Arc;

use akort_daemon_kernel::mesh::credential_row::ACCOUNT_HOLD;
use rusqlite::params;

use crate::cliproxy_refresh::recover_moves_with_reader;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::routing::accounts::test_support::{Dir, PROXY, Shown, insert, local};
use crate::routing::accounts::{
    Binding, MOVE_AGENT_ID, MOVE_REASON, MoveOutcome, NewAccount, SecretScheme, account_secret_ref,
    get,
};

/// A move `m1` of the account `native` to `proxied`, which an earlier process left pending.
#[cfg(unix)]
async fn leave_move_pending(daemon: &AkortDaemon, dir: &Dir, shown: &Arc<Shown>) {
    let pool = dir.pool(shown.clone());
    let native = local(&pool, "native");
    let (binding, pin) = pool.checked_binding(&native).unwrap();
    let target = NewAccount {
        account_id: "proxied".into(),
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", "proxied"),
        },
        ..native.clone()
    };
    let staged = (native.clone(), target.clone());
    daemon
        .host(move |tx| {
            let (native, target) = &staged;
            insert(tx.sql, native, &binding, pin.as_ref(), false, 1).unwrap();
            insert(tx.sql, target, &target.binding, None, false, 1).unwrap();
            tx.sql
                .execute(
                    "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                           to_account_id, reason, outcome, started_at_ms)
                         VALUES ('m1', ?1, 'claude', 'native', 'proxied', ?2, 'pending', 1)",
                    params![MOVE_AGENT_ID, MOVE_REASON],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn recovering_a_move_wakes_whoever_waits_for_its_account() {
    let dir = Dir::new();
    let daemon = crate::domain_tests::open(DaemonConfig::new(dir.0.join("state"))).unwrap();
    let shown = Arc::new(Shown::default());
    leave_move_pending(&daemon, &dir, &shown).await;
    shown.0.lock().unwrap().insert("proxied".into(), true);

    let hold_ended = daemon.wakes().on(&[ACCOUNT_HOLD]);
    assert_eq!(
        recover_moves_with_reader(&daemon, shown).await.unwrap(),
        [("m1".to_owned(), Ok(MoveOutcome::RolledBack))]
    );
    // The permit is stored by the commit, so it is there already.
    tokio::time::timeout(std::time::Duration::ZERO, hold_ended.notified())
        .await
        .expect("the commit that ends the move wakes its waiters");
}

#[cfg(unix)]
#[tokio::test]
async fn f210_async_recovery_reads_upstream_then_rolls_a_pending_move_back() {
    let dir = Dir::new();
    let daemon = crate::domain_tests::open(DaemonConfig::new(dir.0.join("state"))).unwrap();
    let shown = Arc::new(Shown::default());
    assert!(
        recover_moves_with_reader(&daemon, shown.clone())
            .await
            .unwrap()
            .is_empty()
    );

    leave_move_pending(&daemon, &dir, &shown).await;

    assert_eq!(
        recover_moves_with_reader(&daemon, shown.clone())
            .await
            .unwrap(),
        [("m1".to_owned(), Ok(MoveOutcome::AwaitingQuiescence))],
        "no upstream read shows the target quiesced yet"
    );
    shown.0.lock().unwrap().insert("proxied".into(), true);
    assert_eq!(
        recover_moves_with_reader(&daemon, shown.clone())
            .await
            .unwrap(),
        [("m1".to_owned(), Ok(MoveOutcome::RolledBack))]
    );
    let enabled = crate::internal::store(&daemon)
        .read_sql(|sql| Ok(get(sql, "native").unwrap().unwrap().enabled))
        .await
        .unwrap();
    assert!(enabled);
    assert!(
        recover_moves_with_reader(&daemon, shown)
            .await
            .unwrap()
            .is_empty()
    );
}
