//! What akortd hands to the daemon it opens and to the launches of its agents.

use akort_daemon_harness::routing::upstream::{UpstreamSource, VaultUpstreams};
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::mesh::PeerDaemons;
use akort_daemon_mesh::credentials::LeaseStore;
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;

use super::super::boot::{abort_and_join, client_key_vault, daemon_config, open_failure};
use super::super::listeners::SocketList;
use super::*;

#[test]
fn akortd_holds_peer_daemons_back_and_hears_of_a_failed_writer() {
    let raw = ["--state-dir", S_DIR, "--environment-name", "Desk"];
    let parsed = parse(args(&raw), no_env).expect("parse");
    let providers = providers_of(&parsed);
    let workspaces = Arc::new(WorkspaceResolver::new(Vec::new()).expect("no workspaces"));
    let resources = no_memory_groups();
    let config = daemon_config(
        &parsed,
        &providers,
        &workspaces,
        &Arc::<SocketList>::default(),
        &resources,
    );
    assert_eq!(config.peer_daemons, PeerDaemons::HeldBack);
    assert!(config.writer_failure_hook.is_some());
    assert_eq!(config.environment_name, "Desk");
    assert_eq!(config.state_dir, PathBuf::from(S_DIR));
    assert!(
        config
            .resources
            .is_some_and(|used| Arc::ptr_eq(&used, &resources))
    );
}

#[test]
fn only_a_panicked_writer_ends_the_start_without_a_shutdown() {
    let failure = |error| open_failure(S_DIR.as_ref(), error);
    assert!(matches!(
        failure(DaemonError::WriterPanicked),
        StartupError::WriterFailed(message) if message.contains(S_DIR)
    ));
    assert!(matches!(
        failure(DaemonError::WriterStopped),
        StartupError::Failed(message) if message.contains(S_DIR)
    ));
}

/// One account on its own login and one behind a CLIProxy.
async fn add_accounts(daemon: &AkortDaemon) {
    use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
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
}

#[tokio::test]
async fn without_a_secret_store_only_a_cliproxy_launch_is_refused() {
    let dir = temp_state_dir("no-vault");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open");
    add_accounts(&daemon).await;
    for store in [None, Some(Arc::new(LeaseStore::new(None)))] {
        let source = VaultUpstreams::new(dir.clone(), client_key_vault(store));
        assert!(matches!(source.resolve("own").await, Ok(None)));
        let reason = source.resolve("proxied").await.err().expect("refused");
        assert!(reason.contains("no secret store"), "{reason}");
    }
    assert!(
        daemon
            .mesh()
            .credentials()
            .is_some_and(|store| store.vault().is_ok())
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_aborted_loop_is_gone_before_the_shutdown_goes_on() {
    let held = Arc::new(());
    let inside = held.clone();
    let task = tokio::spawn(async move {
        let _inside = inside;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    abort_and_join("test", task).await;
    assert_eq!(Arc::strong_count(&held), 1);
}
