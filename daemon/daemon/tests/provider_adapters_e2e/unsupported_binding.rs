//! Codex and OpenCode refuse CLIProxy or custom-endpoint accounts, and Claude refuses custom-endpoint accounts, making no home for them.

use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::adapters::claude::{ClaudeCli, ClaudeConfig, McpBridge};
use akort_daemon_harness::adapters::codex::{CodexAppServer, CodexConfig};
use akort_daemon_harness::adapters::opencode::{OpenCodeConfig, OpenCodeServe};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey};
use akort_daemon_routing::routing::accounts::{
    SecretScheme, SourceBinding, account_secret_ref, register_source,
};
use akort_providers::pool::{LaunchSpec, RuntimeAdapter};

use crate::common::{TestDir, clock, open_plain};

const PROVIDERS: [&str; 3] = ["claude", "codex", "opencode"];

/// Why a launch of `key` was refused, whichever step refused it.
async fn refusal(adapter: &dyn RuntimeAdapter, key: &SessionKey, spec: &LaunchSpec) -> String {
    let launched = match adapter.prepare(key, spec).await {
        Ok(prepared) => {
            let binding = SessionBinding::fresh(prepared);
            adapter.spawn(key, spec, &binding).await.map(drop)
        }
        Err(error) => Err(error),
    };
    match launched {
        Err(PoolError::LaunchRefused(reason)) => reason,
        other => panic!("{key:?} was not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_cli_refuses_a_proxied_or_custom_account_and_makes_no_home() {
    let dir = TestDir::new("unsupported-binding");
    let daemon = open_plain(&dir, "env-unsupported", clock());
    daemon
        .host(|tx| {
            for provider in PROVIDERS {
                let custom = SourceBinding::Endpoint("https://gateway.example/v1");
                register_source(tx, provider, &format!("{provider}-custom"), "", 1, custom)
                    .expect("custom source");
                if provider != "claude" {
                    let proxied = format!("{provider}-proxied");
                    let secret_ref = account_secret_ref(SecretScheme::Keychain, provider, &proxied);
                    let inserted = tx.sql.execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
                         VALUES (?1, ?2, ?1, 'cliproxy', 0, 1, 'cliproxy', 'https://proxy.example', ?3, 1, 1)",
                        [proxied.as_str(), provider, secret_ref.as_str()],
                    );
                    assert_eq!(inserted.expect("proxied source"), 1);
                }
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed the sources");
    let state = daemon.state_dir().to_path_buf();
    let work = TestDir::new("unsupported-binding-work");
    let spec = LaunchSpec {
        cwd: work.path().to_path_buf(),
        ..LaunchSpec::default()
    };
    let binary = PathBuf::from("/bin/true");
    let bridge = McpBridge {
        command: "/bin/true".into(),
        args: Vec::new(),
    };
    for provider in PROVIDERS {
        let host = Arc::new(ProcfsHost);
        let adapter: Arc<dyn RuntimeAdapter> = match provider {
            "claude" => Arc::new(ClaudeCli::new(
                host,
                ClaudeConfig {
                    binary: binary.clone(),
                    state_dir: Some(state.clone()),
                    mcp_bridge: Some(bridge.clone()),
                    ..ClaudeConfig::default()
                },
            )),
            "codex" => Arc::new(CodexAppServer::new(
                host,
                CodexConfig {
                    binary: binary.clone(),
                    state_dir: state.join("codex"),
                    ..CodexConfig::default()
                },
            )),
            _ => Arc::new(OpenCodeServe::new(
                host,
                OpenCodeConfig {
                    binary: binary.clone(),
                    state_dir: state.join("opencode"),
                    ..OpenCodeConfig::default()
                },
            )),
        };
        let cases: &[(&str, &str)] = match provider {
            "claude" => &[("custom", "a custom endpoint")],
            _ => &[("proxied", "CLIProxy"), ("custom", "a custom endpoint")],
        };
        for &(account, kind) in cases {
            let key = SessionKey {
                agent_id: "agent-1".into(),
                harness_key: provider.into(),
                provider_key: provider.into(),
                account_key: format!("{provider}-{account}"),
            };
            let reason = refusal(adapter.as_ref(), &key, &spec).await;
            let expected = format!(
                "account {} is reached through {kind}, which {provider} agents cannot use yet",
                key.account_key
            );
            assert!(reason.contains(&expected), "{reason}");
            for home in ["agent-home", "accounts", "opencode-shared"] {
                assert!(!state.join(home).exists(), "{provider} made {home}");
            }
        }
    }
    daemon.shutdown();
}
