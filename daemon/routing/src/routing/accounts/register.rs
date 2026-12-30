//! Adds one account source inside a caller's transaction, for the Atlas seed and tests.

use std::sync::Arc;

use super::{
    AccountError, AccountPool, AccountSource, Binding, NewAccount, NoVaultProxyReader, ProxyReads,
    SecretScheme, account_secret_ref, atomic, env_user_home, load, write_label,
};
use crate::capacity::tx_state_dir;
use crate::storage::Tx;

/// What a registered source reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceBinding<'a> {
    /// The account's own isolated CLI home, created when it is missing.
    OwnHome,
    /// A keyless endpoint at this base URL.
    Endpoint(&'a str),
    /// An endpoint at this base URL whose row names the account's keychain entry; no key is stored.
    KeyedEndpoint(&'a str),
}

/// Inserts one enabled source through the AddAccountSource checks. The caller owns the Account rows.
pub fn register_source(
    tx: &mut Tx,
    provider: &str,
    account_id: &str,
    label: &str,
    priority: u32,
    binding: SourceBinding<'_>,
) -> Result<AccountSource, AccountError> {
    let user_home = env_user_home();
    let state_dir = tx_state_dir(tx).ok_or_else(|| AccountError::Invalid {
        field: "state_dir",
        reason: "an account source needs a daemon with a state dir".into(),
    })?;
    let pool = AccountPool::open(
        state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        false,
    )?;
    let custom = |base_url: &str, secret_ref| Binding::Custom {
        base_url: base_url.to_owned(),
        secret_ref,
    };
    let (provider_account_id, binding) = match binding {
        SourceBinding::OwnHome => (
            format!("local:{provider}:{account_id}"),
            Binding::Local {
                home_path: pool.local_home(provider, account_id),
            },
        ),
        SourceBinding::Endpoint(url) => (format!("custom:{account_id}"), custom(url, None)),
        SourceBinding::KeyedEndpoint(url) => {
            let secret_ref = account_secret_ref(SecretScheme::Keychain, provider, account_id);
            (
                format!("custom:{account_id}"),
                custom(url, Some(secret_ref)),
            )
        }
    };
    let account = NewAccount {
        account_id: account_id.to_owned(),
        provider: provider.to_owned(),
        provider_account_id,
        priority,
        binding,
    };
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let mut created_home = false;
    let row = atomic(sql, || {
        if matches!(account.binding, Binding::Local { .. }) {
            (_, created_home) = pool.create_local_home(provider, account_id)?;
        }
        pool.insert_checked(sql, &account, true, &ProxyReads::none(), now_ms)?;
        write_label(sql, account_id, label, false, now_ms)?;
        load(sql, account_id)
    });
    if created_home {
        let undo = move || pool.remove_created_home(&account.provider, &account.account_id);
        match &row {
            Ok(_) => tx.on_rollback(undo),
            Err(_) => undo(),
        }
    }
    row
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::super::test_support::Dir;
    use super::super::{list, rejection, verify_fresh_launch};
    use super::*;
    use crate::error::{Rejection, invalid};
    use crate::state::DaemonState;
    use crate::storage::{DATABASE_FILE, OpenOptions, Store, run_detached};

    /// Runs `decide` in one host transaction of a store on `dir`'s state dir.
    fn write<R>(
        dir: &Dir,
        decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>,
    ) -> Result<R, Rejection> {
        let mut decided = None;
        let store = Store::open(
            OpenOptions {
                state_dir: &dir.0.join("state"),
                environment_id: Some("env-register"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Default::default(),
                mesh: Default::default(),
            },
            |writer| {
                decided = Some(writer.internal(decide)?);
                Ok(())
            },
        );
        drop(store.expect("open the store"));
        decided.expect("the transaction ran")
    }

    fn home(dir: &Dir, provider: &str, account_id: &str) -> PathBuf {
        dir.0.join("state/accounts").join(provider).join(account_id)
    }

    fn sql(dir: &Dir) -> Connection {
        Connection::open(dir.0.join("state").join(DATABASE_FILE)).unwrap()
    }

    #[test]
    fn registered_sources_pass_the_fresh_launch_checks() {
        let dir = Dir::new();
        let url = "https://gpu.example/v1";
        let rows = write(&dir, |tx| {
            [
                ("claude", "own", 7, SourceBinding::OwnHome),
                ("local_v1", "open", 8, SourceBinding::Endpoint(url)),
                ("local_v1", "keyed", 9, SourceBinding::KeyedEndpoint(url)),
            ]
            .into_iter()
            .map(|(provider, id, priority, binding)| {
                register_source(tx, provider, id, "Work", priority, binding).map_err(rejection)
            })
            .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();

        let own = home(&dir, "claude", "own");
        let secret_ref = account_secret_ref(SecretScheme::Keychain, "local_v1", "keyed");
        let custom = |secret_ref| Binding::Custom {
            base_url: url.into(),
            secret_ref,
        };
        let expected = [
            (
                "local:claude:own",
                7,
                Binding::Local {
                    home_path: own.clone(),
                },
                Some(own),
            ),
            ("custom:open", 8, custom(None), None),
            ("custom:keyed", 9, custom(Some(secret_ref)), None),
        ];
        assert_eq!(rows.len(), expected.len());
        let sql = sql(&dir);
        for (row, (identity, priority, binding, launches_in)) in rows.iter().zip(expected) {
            assert_eq!(row.provider_account_id, identity);
            assert_eq!((row.priority, row.generation), (priority, 1));
            assert_eq!((row.enabled, row.label.as_str()), (true, "Work"));
            assert_eq!(row.binding, binding);
            let launch = verify_fresh_launch(&sql, &dir.0.join("state"), row).unwrap();
            assert_eq!(launch, launches_in);
        }
    }

    #[test]
    fn a_rolled_back_registration_leaves_no_home() {
        let dir = Dir::new();
        let own = home(&dir, "claude", "own");
        let refused = write(&dir, |tx| {
            register_source(tx, "claude", "own", "", 0, SourceBinding::OwnHome)
                .map_err(rejection)?;
            assert!(own.is_dir(), "the home exists inside the transaction");
            Err::<(), _>(invalid())
        });
        assert!(refused.is_err());
        assert!(!own.exists());
        assert_eq!(list(&sql(&dir), "claude").unwrap(), []);
    }

    #[test]
    fn a_refused_registration_removes_only_the_home_it_created() {
        let dir = Dir::new();
        write(&dir, |tx| {
            let too_long = "x".repeat(257);
            let error = register_source(tx, "codex", "new", &too_long, 0, SourceBinding::OwnHome)
                .unwrap_err();
            assert!(
                matches!(error, AccountError::Invalid { field: "label", .. }),
                "{error}"
            );
            register_source(tx, "codex", "kept", "", 0, SourceBinding::OwnHome)
                .map_err(rejection)?;
            let error =
                register_source(tx, "codex", "kept", "", 0, SourceBinding::OwnHome).unwrap_err();
            assert!(matches!(error, AccountError::Duplicate(_)), "{error}");
            Ok(())
        })
        .unwrap();
        assert!(!home(&dir, "codex", "new").exists());
        assert!(home(&dir, "codex", "kept").is_dir());
        assert_eq!(list(&sql(&dir), "codex").unwrap().len(), 1);
    }

    #[test]
    fn a_transaction_without_a_state_dir_is_refused() {
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            for binding in [
                SourceBinding::OwnHome,
                SourceBinding::Endpoint("https://gpu.example/v1"),
            ] {
                let error = register_source(tx, "local_v1", "gpu", "", 0, binding).unwrap_err();
                assert!(
                    matches!(
                        error,
                        AccountError::Invalid {
                            field: "state_dir",
                            ..
                        }
                    ),
                    "{error}"
                );
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
    }
}
