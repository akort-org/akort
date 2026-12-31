//! No CLI runs on a custom endpoint and only Claude runs on a CLIProxy; every launch check refuses any other such row and makes no home.

use super::test_support::{Dir, PROXY, Shown, insert};
use super::*;

const CUSTOM: &str = "https://gateway.example/v1";

fn proxied(provider: &str) -> NewAccount {
    let account_id = format!("{provider}-proxy");
    NewAccount {
        provider: provider.into(),
        provider_account_id: format!("org-{account_id}"),
        priority: 0,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, provider, &account_id),
        },
        account_id,
    }
}

fn custom(provider: &str) -> NewAccount {
    let account_id = format!("{provider}-custom");
    NewAccount {
        provider: provider.into(),
        provider_account_id: format!("org-{account_id}"),
        priority: 0,
        binding: Binding::Custom {
            base_url: CUSTOM.into(),
            secret_ref: None,
        },
        account_id,
    }
}

/// A registered row in the database a launch opens.
fn stored(sql: &Connection, account: &NewAccount) -> AccountSource {
    insert(sql, account, &account.binding, None, true, 1).unwrap();
    load(sql, &account.account_id).unwrap()
}

#[test]
fn every_launch_check_refuses_a_binding_the_cli_cannot_use() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let mut sql = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut sql).unwrap();
    let pool = AccountPool::open(&state, Some(&user), Arc::new(Shown::default()), false).unwrap();
    for provider in ["claude", "codex", "opencode", "antigravity"] {
        let proxy = (provider != "claude").then(|| (proxied(provider), "CLIProxy"));
        let endpoint = (custom(provider), "a custom endpoint");
        for (account, kind) in proxy.into_iter().chain([endpoint]) {
            let row = stored(&sql, &account);
            let id = &row.account_id;
            assert_eq!(unsupported_binding(&row), Some(kind));
            let expected = format!(
                "account {id} is reached through {kind}, which {provider} agents cannot use yet"
            );

            let fresh = verify_fresh_launch(&sql, &state, &row).unwrap_err();
            assert_eq!(fresh.to_string(), expected);
            let decision = PoolDecision::FreshSession {
                from_account_id: "previous".into(),
                account: row.clone(),
                handoff_artifact_id: None,
            };
            let failover = pool
                .prepare_failover_launch(&sql, "agent", provider, provider, decision)
                .unwrap_err();
            assert_eq!(failover.to_string(), expected);
            let cached = state.join("cached-home");
            for explicit in [None, Some(cached.as_path())] {
                assert_eq!(
                    resolve_and_verify_launch_home(&state, provider, id, explicit, &[&user]),
                    Err(expected.clone())
                );
            }
        }
    }
    assert!(!state.join("accounts").exists(), "no home was made");
}

#[test]
fn a_claude_account_behind_a_cliproxy_passes_every_launch_check_without_a_home() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let mut sql = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut sql).unwrap();
    let pool = AccountPool::open(&state, Some(&user), Arc::new(Shown::default()), false).unwrap();
    let row = stored(&sql, &proxied("claude"));
    assert_eq!(unsupported_binding(&row), None);
    assert_eq!(verify_fresh_launch(&sql, &state, &row).unwrap(), None);
    let decision = PoolDecision::FreshSession {
        from_account_id: "previous".into(),
        account: row.clone(),
        handoff_artifact_id: None,
    };
    let failover = pool
        .prepare_failover_launch(&sql, "agent", "claude", "claude", decision)
        .unwrap();
    assert_eq!(failover.session_key.account_key, row.account_id);
    assert_eq!(failover.home, None);
    assert_eq!(
        resolve_and_verify_launch_home(&state, "claude", &row.account_id, None, &[&user]),
        Ok(None)
    );
    assert!(!state.join("accounts").exists(), "no home was made");
}

#[test]
fn a_local_v1_endpoint_is_supported_and_its_cliproxy_row_is_not() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let sql = dir.db();
    let endpoint = stored(&sql, &custom("local_v1"));
    assert_eq!(unsupported_binding(&endpoint), None);
    assert_eq!(verify_fresh_launch(&sql, &state, &endpoint).unwrap(), None);
    let proxy = stored(&sql, &proxied("local_v1"));
    assert_eq!(unsupported_binding(&proxy), Some("CLIProxy"));
}
