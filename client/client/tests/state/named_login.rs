//! Shadow and live gRPC agree on a named sign-in: same id, label, home, refusals and reported accounts folder.
#![cfg(unix)]

use crate::common;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::common::{issue_code, meta, phase, scope, target, until, within};
use akort_accounts::account_name::{account_home_path, named_account};
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, Collection, GrpcAuth, InterestSpec,
    NamedLoginOutcome, StoreSnapshot, connect_with_auth, named_login_outcome, v1,
};
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::{self, LocalLoginConfig, LocalLoginOutcome};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use tokio::sync::oneshot;

struct Live {
    daemon: Arc<AkortDaemon>,
    stop: Option<oneshot::Sender<()>>,
    dir: std::path::PathBuf,
}

impl Live {
    async fn start() -> (Self, BackendMode, GrpcAuth) {
        let dir = std::env::temp_dir().join(format!("akort-named-{}", uuid::Uuid::now_v7()));
        let config = DaemonConfig::new(&dir)
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_atlas_seed()
            .with_trusted_local_device(Some(common::DEVICE.to_owned()));
        let daemon = AkortDaemon::open(config).expect("open daemon");
        let command = LocalLoginCommand {
            binary: "true".into(),
            args: Vec::new(),
        };
        accounts::set_local_login_config(
            daemon.state_dir(),
            LocalLoginConfig {
                commands: BTreeMap::from([("codex".to_owned(), command)]),
                timeout: Duration::from_secs(10),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let endpoint = format!("grpc://{}", listener.local_addr().expect("local addr"));
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        let auth = GrpcAuth::owner(common::DEVICE, daemon.owner_session_token());
        let live = Self {
            daemon,
            stop: Some(stop),
            dir,
        };
        (live, BackendMode::parse(&endpoint).expect("mode"), auth)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        accounts::clear_local_login_config(self.daemon.state_dir());
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, PartialEq)]
struct Added {
    label: String,
    priority: u32,
    enabled: bool,
    generation: u64,
    upstream_identity: String,
    home_is_the_preview: bool,
    account_label: String,
    account_status: Option<i32>,
}

#[derive(Debug, PartialEq)]
struct Observed {
    first: Added,
    second: Added,
    phases: Vec<(v1::ReceiptPhase, Option<v1::IssueCode>)>,
    refusals: Vec<String>,
    sources: usize,
}

fn added(snapshot: &StoreSnapshot, provider: &str, name: &str) -> Added {
    let id = named_account(provider, name).unwrap().account_id;
    let source = &snapshot.account_sources[&id];
    let root = snapshot.accounts_root.as_deref().expect("accounts folder");
    let account = &snapshot.accounts[&id];
    Added {
        label: source.label.clone(),
        priority: source.priority,
        enabled: source.enabled,
        generation: source.generation,
        upstream_identity: source.upstream_identity.clone(),
        home_is_the_preview: source.home_path.as_deref()
            == Some(account_home_path(root, provider, &id).as_str()),
        account_label: account.label.clone(),
        account_status: account.status,
    }
}

async fn observe(client: Arc<dyn AkortClient>, live: Option<&Live>) -> Observed {
    let store = AkortStore::new(client.clone(), scope());
    store.open_environment_interest();
    store.open_interest(InterestSpec {
        interest_id: "routing".into(),
        collection: Collection::Routing,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    store.start();
    until(&store, |snapshot| snapshot.accounts_root.is_some()).await;

    let mut phases = Vec::new();
    let mut seen = Vec::new();
    for name in ["Client work", "Müşteri"] {
        let receipt = within(store.launch_named_account_login("codex", name))
            .await
            .expect("sign in");
        phases.push((phase(&receipt), issue_code(&receipt)));
        let request_id = receipt.client_request_id.clone();
        if let Some(live) = live {
            let session = receipt.result.expect("session").id;
            let dir = live.daemon.state_dir();
            let status = accounts::wait_local_login(dir, &session, Duration::from_secs(10)).await;
            assert_eq!(
                status.expect("status").outcome,
                LocalLoginOutcome::Succeeded
            );
        }
        let account_id = named_account("codex", name).unwrap().account_id;
        let added_outcome = NamedLoginOutcome::Added { account_id };
        until(&store, move |snapshot| {
            named_login_outcome(snapshot, &request_id) == added_outcome
        })
        .await;
        let id = named_account("codex", name).unwrap().account_id;
        until(&store, move |snapshot| snapshot.accounts.contains_key(&id)).await;
        within(store.refresh_account_sources()).await.expect("list");
        seen.push(added(&store.snapshot(), "codex", name));
    }
    for (provider, name) in [("codex", "client WORK"), ("local_v1", "Work")] {
        let receipt = within(store.launch_named_account_login(provider, name))
            .await
            .expect("answered");
        phases.push((phase(&receipt), issue_code(&receipt)));
    }

    let mut refusals = Vec::new();
    for (source_id, name) in [("", "a/b"), ("", ""), ("", ".."), ("codex-main", "Work")] {
        let request = v1::LaunchLocalAccountLoginRequest {
            meta: meta(target(), 0),
            source_id: source_id.into(),
            provider_key: "codex".into(),
            account_name: Some(name.into()),
            ..Default::default()
        };
        match within(client.launch_local_account_login(request)).await {
            Err(ClientError::InvalidArgument(reason)) => refusals.push(reason),
            other => panic!("{name:?} was not refused: {other:?}"),
        }
    }
    within(store.refresh_account_sources()).await.expect("list");
    let sources = store.snapshot().account_sources.len();
    store.close();
    let second = seen.pop().unwrap();
    Observed {
        first: seen.pop().unwrap(),
        second,
        phases,
        refusals,
        sources,
    }
}

#[tokio::test]
async fn a_named_sign_in_looks_the_same_on_both_backends() {
    let (shadow, _controls) = common::shadow();
    let demo = observe(shadow, None).await;
    assert_eq!(demo.first.label, "Client work");
    assert_eq!((demo.first.priority, demo.second.priority), (103, 104));
    assert_eq!(demo.second.account_label, "Müşteri");
    assert!(demo.first.home_is_the_preview);
    assert_eq!(demo.sources, 9, "seven seeded and two added");
    use v1::{IssueCode, ReceiptPhase};
    assert_eq!(
        demo.phases[2..],
        [
            (ReceiptPhase::Rejected, Some(IssueCode::RevisionConflict)),
            (ReceiptPhase::Rejected, Some(IssueCode::Unsupported)),
        ]
    );

    let (live, mode, auth) = Live::start().await;
    let connected = connect_with_auth(mode, Some(auth)).await.expect("connect");
    let real = observe(connected.client.clone(), Some(&live)).await;
    assert_eq!(demo, real);
}

#[tokio::test]
async fn the_demo_host_reports_a_sample_folder_and_keeps_imported_names() {
    let (client, _controls) = common::shadow();
    let store = AkortStore::new(client, scope());
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: "claude-client-work".into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "claude".into(),
        label: "Client work".into(),
        enabled: true,
        upstream_identity: "local:claude:client-work".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    };
    let import = Some("/Users/me/.claude".to_owned());
    let receipt = within(store.add_account_source_with_import(source, import))
        .await
        .expect("add");
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    within(store.refresh_account_sources()).await.expect("list");
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.accounts_root.as_deref(),
        Some("/Users/me/.akort/accounts")
    );
    let row = &snapshot.account_sources["claude-client-work"];
    assert_eq!(row.label, "Client work");
    assert_eq!(
        row.home_path.as_deref(),
        Some("/Users/me/.akort/accounts/claude/claude-client-work")
    );
    store.close();
}
