//! T15 (rename half): syncing a renamed account source keeps `sign_in_required` and its usable count.

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

#[test]
fn renaming_a_marked_account_keeps_sign_in_required() {
    let mut state = DaemonState::default();
    let binding = Binding::Local {
        home_path: PathBuf::from("/tmp/claude-home"),
    };
    let new = NewAccount {
        account_id: "acct-claude".into(),
        provider: "claude".into(),
        provider_account_id: "org-1".into(),
        priority: 0,
        binding: binding.clone(),
    };
    let mut renamed = as_source(&new, &binding);
    renamed.enabled = true;
    renamed.generation = 2;
    renamed.label = "Renamed account".into();

    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.put(v1::Harness {
            r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
            harness_key: "claude".into(),
            account_count: 1,
            ..Default::default()
        });
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "acct-claude", 1)),
            harness_key: "claude".into(),
            label: "Original".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            sign_in_required: Some("Sign in again.".into()),
            ..Default::default()
        });
        sync_routable_account_in_tx(tx, &renamed);
        Ok(())
    })
    .expect("storage")
    .expect("commit");

    let account = state.get::<v1::Account>("acct-claude").expect("account");
    assert_eq!(account.label, "Renamed account");
    assert_eq!(account.sign_in_required.as_deref(), Some("Sign in again."));
    let harness = state.get::<v1::Harness>("claude").expect("harness");
    assert_eq!(harness.account_count, 0);
}
