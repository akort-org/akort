use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::daemon::test_support::account_port::FakeAccountPort;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::ids;
use crate::routing::accounts::{
    LocalLoginCommand, LocalLoginConfig, clear_local_login_config, set_local_login_config,
};
use crate::test_support::TempDir;
use crate::v1;

struct Host {
    daemon: Arc<AkortDaemon>,
    state: PathBuf,
    _dir: TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = TempDir::new("unnamed-login");
        let state = std::fs::canonicalize(&dir.0).unwrap().join("state");
        let config = DaemonConfig::new(&state)
            .with_environment(ids::ENV_LOCAL, "Local")
            .with_account_providers(Arc::new(FakeAccountPort::signing_in("exit 0")));
        Self {
            daemon: AkortDaemon::open(config).expect("open daemon"),
            state,
            _dir: dir,
        }
    }

    /// The refusal of a sign-in, or `None` when it was accepted.
    async fn sign_in(&self, provider: &str, source: &str) -> Option<v1::IssueCode> {
        let request = v1::LaunchLocalAccountLoginRequest {
            meta: Some(meta()),
            provider_key: provider.into(),
            source_id: source.into(),
            ..Default::default()
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await.unwrap();
        let phase = receipt.phase();
        let refused = receipt.issue.map(|issue| issue.code());
        assert_eq!(refused.is_some(), phase == v1::ReceiptPhase::Rejected);
        refused
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        clear_local_login_config(&self.state);
        self.daemon.shutdown();
    }
}

fn meta() -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: Actor::owner().device,
    }
}

#[tokio::test]
async fn an_unnamed_sign_in_without_a_hook_is_refused_before_it_is_accepted() {
    let host = Host::new();
    let seeded = host.daemon.host(|tx| {
        let row = "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('src-open', 'opencode', 'acct-1', 'local', 0, 'local_harness', '/a/one', 0, 0)";
        tx.sql.execute(row, []).expect("seed account");
        Ok(())
    });
    seeded.await.unwrap().unwrap();
    let unsupported = Some(v1::IssueCode::Unsupported);
    assert_eq!(host.sign_in("opencode", "").await, unsupported);
    assert_eq!(host.sign_in("", "src-open").await, unsupported);
    assert_eq!(
        host.sign_in("codex", "").await,
        unsupported,
        "not installed"
    );
    assert!(!host.state.join("accounts/opencode").exists());
    assert_eq!(host.sign_in("claude", "").await, None);
}

#[tokio::test]
async fn an_override_decides_alone_which_unnamed_sign_ins_run() {
    let host = Host::new();
    let command = LocalLoginCommand {
        binary: "/bin/true".into(),
        args: Vec::new(),
    };
    let config = LocalLoginConfig {
        commands: BTreeMap::from([("opencode".to_owned(), command)]),
        timeout: Duration::from_secs(10),
    };
    set_local_login_config(&host.state, config);
    assert_eq!(host.sign_in("opencode", "").await, None);
    let refused = host.sign_in("claude", "").await;
    assert_eq!(refused, Some(v1::IssueCode::Unsupported));
}
