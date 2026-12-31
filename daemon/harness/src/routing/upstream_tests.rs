use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;

use super::*;
use crate::daemon::AkortDaemon;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::routing::accounts::{SourceBinding, register_source};

const KEY: &str = "client-key-sekret";
const KEY_NAME: &str = "akort/account/claude/proxied/client-key/a";

#[test]
fn only_http_on_a_loopback_ip_literal_has_a_loopback_address() {
    for (base, expected) in [
        ("http://127.0.0.1:8317", Some("127.0.0.1:8317")),
        ("http://127.0.0.1:8317/v1", Some("127.0.0.1:8317")),
        ("http://127.0.0.2", Some("127.0.0.2:80")),
        ("http://[::1]:8317/", Some("[::1]:8317")),
        ("https://127.0.0.1:8317", None),
        ("https://proxy.test", None),
    ] {
        let expected = expected.map(|address| address.parse().unwrap());
        assert_eq!(loopback_address(base), Ok(expected), "{base}");
    }
    for refused in ["http://localhost:8317", "http://10.0.0.1:8317", "nonsense"] {
        assert!(loopback_address(refused).is_err(), "{refused}");
    }
}

/// One account on its own login, and one on a CLIProxy whose client key is in slot `a`.
async fn accounts(dir: &TempDir) -> Arc<AkortDaemon> {
    let daemon = ts::open(dir, ts::clock());
    daemon
        .host(|tx| {
            register_source(tx, "claude", "own", "own", 0, SourceBinding::OwnHome).expect("own");
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, refresh_owner, base_url, secret_ref,
                       client_secret_ref, created_at_ms, updated_at_ms)
                     VALUES ('proxied', 'claude', 'cliproxy:proxied', 'cliproxy', 1, 'cliproxy',
                       'http://127.0.0.1:8317', 'keychain:akort/account/claude/proxied/api-key',
                       'keychain:akort/account/claude/proxied/client-key/a', 1, 1)",
                    [],
                )
                .expect("proxied");
            Ok(())
        })
        .await
        .expect("host")
        .expect("accounts");
    daemon
}

#[tokio::test]
async fn a_proxied_account_gets_its_grant_and_nothing_unclear_counts_as_no_proxy() {
    let dir = TempDir::new("vault-upstreams");
    let daemon = accounts(&dir).await;
    let vault = Arc::new(MemoryVault::new());
    let source = VaultUpstreams::new(daemon.state_dir().to_path_buf(), vault.clone());

    assert_eq!(source.resolve("own").await, Ok(None));
    source.resolve("missing").await.expect_err("no row");
    source.resolve("proxied").await.expect_err("no key");

    vault.put(KEY_NAME, KEY.as_bytes()).await.expect("stored");
    let grant = source.resolve("proxied").await.unwrap().expect("a proxy");
    assert_eq!(grant.account_key, "proxied");
    assert_eq!(grant.generation, 1);
    assert_eq!(grant.base_url, "http://127.0.0.1:8317");
    assert_eq!(grant.client_key.as_str(), KEY);
    assert_eq!(grant.loopback, Some("127.0.0.1:8317".parse().unwrap()));

    daemon
        .host(|tx| {
            tx.sql
                .execute("UPDATE account_sources SET enabled = 0", [])
                .expect("disabled");
            Ok(())
        })
        .await
        .expect("host")
        .expect("accepted");
    for account in ["own", "proxied"] {
        let reason = source.resolve(account).await.expect_err("turned off");
        assert!(!reason.contains(KEY), "{reason}");
    }
    daemon.shutdown();
}
