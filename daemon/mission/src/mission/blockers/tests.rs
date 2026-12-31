use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

const ACCOUNT: &str = "acct-1";

fn put_account(tx: &mut Tx, sign_in_required: Option<&str>) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
        harness_key: "codex".into(),
        status: Some(AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        sign_in_required: sign_in_required.map(str::to_owned),
        ..Default::default()
    });
}

#[test]
fn an_account_whose_login_was_rejected_is_not_usable() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.sql
            .execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
                   refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
                 VALUES (?1, 'codex', ?1, 'local', 1, 1, 'local_harness', '/home/x', 1, 0, 0)",
                params![ACCOUNT],
            )
            .expect("source");
        put_account(tx, None);
        assert!(AccountReach::read(tx, ACCOUNT)?.usable);
        put_account(tx, Some("the provider rejected this login"));
        assert!(!AccountReach::read(tx, ACCOUNT)?.usable);
        Ok(())
    })
    .expect("ledger")
    .expect("read");
}
