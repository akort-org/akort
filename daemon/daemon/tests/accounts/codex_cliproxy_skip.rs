//! A higher-priority Codex CLIProxy source is skipped with a warning and work goes to the Local Codex account behind it.

use akort_daemon_routing::routing::accounts::{self, SecretScheme, account_secret_ref};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;

use crate::account_pool_routing::{drain_seeded_claude, spawn_probe_receipt};
use crate::common::{self, TestDir, clock};

const PROXIED: &str = "codex-cliproxy-1";

#[tokio::test]
async fn a_codex_cliproxy_source_is_skipped_with_a_warning_for_the_local_account_behind_it() {
    #[cfg(unix)]
    let log = crate::pasted_code_login::silence::log();
    let dir = TestDir::new("codex-cliproxy-skip");
    let daemon = common::open_seeded(&dir, clock());
    common::install_probe_policy(&daemon).await;
    drain_seeded_claude(&daemon).await;

    let secret_ref = account_secret_ref(SecretScheme::Keychain, "codex", PROXIED);
    daemon
        .host(move |tx| {
            let inserted = tx.sql.execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
                 VALUES (?1, 'codex', 'org-codex-proxy', 'cliproxy', 0, 1, 'cliproxy',
                   'https://proxy.example', ?2, 1, 1)",
                [PROXIED, secret_ref.as_str()],
            );
            assert_eq!(inserted.expect("insert codex cliproxy source"), 1);
            let row = accounts::get(tx.sql, PROXIED)
                .expect("read codex cliproxy source")
                .expect("inserted row");
            accounts::sync_routable_account_in_tx(tx, &row);
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed codex cliproxy source");

    let receipt = spawn_probe_receipt(&daemon).await;
    common::assert_accepted(&receipt);
    let agent_id = receipt.result.expect("spawned agent").id;
    let pin = daemon
        .read(|state| state.get::<v1::Pin>(&agent_id).cloned())
        .expect("spawned agent pin");
    assert_eq!(
        pin.route.as_ref().map(|route| route.harness_key.as_str()),
        Some(ids::HARNESS_CODEX),
        "probe fallback lands on Codex"
    );
    assert_eq!(
        pin.account_key,
        ids::ACCOUNT_NORTH,
        "higher-priority Codex CLIProxy source is skipped for the healthy Local Codex account"
    );

    #[cfg(unix)]
    {
        let log = String::from_utf8_lossy(&log.0.lock()).into_owned();
        let skipped = |line: &&str| {
            line.contains("WARN")
                && line.contains("account_id=codex-cliproxy-1")
                && line.contains("account_binding_unsupported")
                && line.contains("CLIProxy")
        };
        assert!(
            log.lines().any(|line| skipped(&line)),
            "the skip is logged: {log}"
        );
    }
    daemon.shutdown();
}
