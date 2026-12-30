// SPDX-License-Identifier: AGPL-3.0-only
//! An owner-added local endpoint routes by its own address, a `--route-endpoint` flag wins, and nothing else is ever called.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_daemon_harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
use akort_daemon_harness::routing::endpoint_source::RouteEndpoints;
use akort_daemon_harness::routing::endpoints::reconcile_route_endpoints;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::session::{PoolError, Prepared, SessionBinding, SessionKey};
use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
use akort_daemon_routing::routing::accounts::{SecretScheme, account_secret_ref};
use akort_daemon_routing::routing::governance::{self, ApprovalScope, ApprovalTuple};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use akort_providers::pool::{LaunchSpec, RuntimeAdapter};
use axum::{Router, routing::post};
use parking_lot::Mutex;

use crate::common::{self, TestDir, assert_accepted, assert_rejected, owner};
use v1::AccountLifecycleStatus as Status;

mod delivery;
mod held;
mod owner_rows;
mod reconcile;

const ACCOUNT: &str = "gpu-own";
const GPU: &str = "https://gpu.example/v1";
const MOVED: &str = "https://moved.example/v1";
const FLAG: &str = "https://flag.example";

type Flags = BTreeMap<String, AccountEndpoint>;

fn flags(url: &str) -> Flags {
    let endpoint = AccountEndpoint {
        url: url.into(),
        secret: None,
    };
    BTreeMap::from([(ACCOUNT.to_owned(), endpoint)])
}

fn local_route() -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_LOCAL_V1.into(),
        model_key: ids::MODEL_QWEN.into(),
        pool_key: ids::POOL_STUDIO_GPU.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

struct Host {
    daemon: Arc<AkortDaemon>,
    dir: TestDir,
}

impl Host {
    fn new(name: &str) -> Self {
        let dir = TestDir::new(name);
        let daemon = common::open_seeded(&dir, common::clock());
        Self { daemon, dir }
    }

    /// A stop and a start with these flags.
    async fn restarted(self, flags: &Flags) -> Self {
        self.daemon.shutdown();
        drop(self.daemon);
        let daemon = common::open_seeded(&self.dir, common::clock());
        let host = Self { daemon, ..self };
        host.start_with(flags).await;
        host
    }

    async fn start_with(&self, flags: &Flags) {
        let reconciled = reconcile_route_endpoints(&self.daemon, flags).await;
        reconciled.expect("reconcile");
    }

    async fn add(&self, url: &str, secret_ref: Option<String>) {
        assert_accepted(&self.submit_add(url, secret_ref).await);
    }

    async fn submit_add(&self, url: &str, secret_ref: Option<String>) -> v1::Receipt {
        let source = v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: ACCOUNT.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            harness_key: "local_v1".into(),
            label: "Own GPU".into(),
            enabled: true,
            base_url: Some(url.into()),
            secret_ref,
            upstream_identity: "own-gpu".into(),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            generation: 1,
            ..Default::default()
        };
        let request = v1::AddAccountSourceRequest {
            meta: common::meta(common::local(), 0),
            source: Some(source),
            ..Default::default()
        };
        self.daemon.submit(&owner(), request).await.expect("add")
    }

    async fn row(&self) -> v1::AccountSource {
        let request = v1::ListAccountSourcesRequest::default();
        let listed = self.daemon.read_account_sources(&owner(), request).await;
        let rows = listed.expect("list").rows;
        let mut own = rows
            .into_iter()
            .filter(|row| row.r#ref.as_ref().is_some_and(|r| r.id == ACCOUNT));
        own.next().expect("own row")
    }

    async fn update(&self, change: impl FnOnce(&mut v1::AccountSource)) {
        assert_accepted(&self.submit_update(change).await);
    }

    async fn submit_update(&self, change: impl FnOnce(&mut v1::AccountSource)) -> v1::Receipt {
        let mut source = self.row().await;
        change(&mut source);
        let request = v1::UpdateAccountSourceRequest {
            meta: common::meta(common::local(), 0),
            source: Some(source),
        };
        self.daemon.submit(&owner(), request).await.expect("update")
    }

    async fn set_status(&self, harness: &str, account: &str, status: Status) -> v1::Receipt {
        let request = v1::SetAccountStatusRequest {
            idempotency_key: common::rid(),
            harness_id: harness.into(),
            account_id: account.into(),
            status: Some(status as i32),
            drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
        };
        self.daemon.submit(&owner(), request).await.expect("status")
    }

    fn account_status(&self, account: &str) -> Option<i32> {
        self.daemon
            .read(|state| state.get::<v1::Account>(account).and_then(|row| row.status))
    }

    /// The stored endpoint's address and the account's probe epoch.
    fn stored(&self) -> (Option<String>, u64) {
        self.daemon.read(|state| {
            let meta = &state.internal.accounts[ACCOUNT];
            let url = meta.endpoint.as_ref().map(|endpoint| endpoint.url.clone());
            (url, meta.probe_epoch)
        })
    }

    fn adapter_with(&self, ledger: Arc<TurnLedger>) -> LocalOpenAiV1 {
        let source = RouteEndpoints::new(self.daemon.clone(), ledger);
        LocalOpenAiV1::new(LocalV1Config::default()).with_endpoints(Arc::new(source))
    }

    async fn refusal(&self) -> String {
        let ledger = Arc::new(TurnLedger::manual(self.daemon.clone()));
        match open_session(&self.adapter_with(ledger)).await {
            Err(PoolError::LaunchRefused(message)) => message,
            other => panic!("expected a refused launch, got {other:?}"),
        }
    }

    /// Routes implementers to the local model.
    async fn route_implementers(&self, require_approval: bool) {
        let stored = self.daemon.host(move |tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(local_route()),
                ..Default::default()
            });
            let now_ms = tx.now.timestamp_millis();
            governance::put_policy(
                tx.sql,
                "implementer",
                ids::MODEL_QWEN,
                require_approval,
                None,
                now_ms,
            )
            .map(drop)
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))
        });
        stored.await.expect("host").expect("implementer route");
    }

    async fn spawn(&self) -> v1::Receipt {
        let request = v1::SpawnRequest {
            meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
            parent_id: ids::AGENT_COORDINATOR.into(),
            role_key: "implementer".into(),
            owned_files: vec!["src/f0.rs".into()],
            action: Some(v1::SpawnAction::Implement as i32),
            task_text: Some("do it".into()),
            ..Default::default()
        };
        self.daemon.submit(&owner(), request).await.expect("spawn")
    }

    /// The accepted child and, when the owner must decide first, the open card.
    async fn spawned(&self) -> (String, Option<(String, v1::ModelApprovalBinding)>) {
        let receipt = self.spawn().await;
        assert_accepted(&receipt);
        let child = receipt.result.expect("child").id;
        let card = self.daemon.read(|state| {
            let mut requests = state.rows::<v1::OwnerRequest>().values();
            requests.find_map(|request| match request.body.as_ref() {
                Some(v1::owner_request::Body::ModelApproval(body))
                    if request.source_id == child && request.resolution.is_none() =>
                {
                    Some((request.r#ref.clone()?.id, body.binding.clone()?))
                }
                _ => None,
            })
        });
        (child, card)
    }

    /// The owner's standing approval of what the card asked.
    async fn grant(&self, binding: v1::ModelApprovalBinding, scope: ApprovalScope) {
        let granted = self.daemon.host(move |tx| {
            let refused = |_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported);
            let tuple = ApprovalTuple::from_binding(&binding).map_err(refused)?;
            let approval_id: String = tx
                .sql
                .query_row(
                    "SELECT approval_id FROM model_approval_bindings WHERE state = 'pending' AND route_spec = ?1",
                    [&binding.route_spec],
                    |row| row.get(0),
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::NotFound))?;
            governance::decide_approval_with_scope(
                tx.sql,
                "implementer",
                &approval_id,
                &tuple,
                true,
                scope,
                "owner",
                tx.now.timestamp_millis(),
            )
            .map_err(refused)
        });
        let grant = granted.await.expect("host").expect("grant");
        assert!(grant.is_some());
    }

    async fn approve(&self, card: &(String, v1::ModelApprovalBinding)) -> v1::Receipt {
        let request = v1::ApproveModelRequest {
            meta: common::meta(common::local(), 0),
            request_id: card.0.clone(),
            binding: Some(card.1.clone()),
        };
        self.daemon
            .submit(&owner(), request)
            .await
            .expect("approve")
    }
}

/// Opens a session of the owner's account.
async fn open_session(adapter: &LocalOpenAiV1) -> Result<(), PoolError> {
    let key = SessionKey {
        agent_id: "agent-1".into(),
        harness_key: ids::HARNESS_LOCAL_V1.into(),
        provider_key: "local".into(),
        account_key: ACCOUNT.into(),
    };
    let binding = SessionBinding::fresh(Prepared::default());
    let opened = adapter.spawn(&key, &LaunchSpec::default(), &binding).await;
    opened.map(drop)
}

/// A server that answers only `/v1/chat/completions` and records which `name` was called.
async fn serve(name: &'static str, calls: &Arc<Mutex<Vec<&'static str>>>) -> String {
    let calls = Arc::clone(calls);
    let answer = move || async move {
        calls.lock().push(name);
        (
            [("content-type", "text/event-stream")],
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
    };
    let app = Router::new().route("/v1/chat/completions", post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn an_endpoint_added_in_the_app_is_dispatched_to_and_called() {
    let host = Host::new("route-added");
    let calls = Arc::default();
    let base = serve("own", &calls).await;
    host.add(&format!("{base}/v1"), None).await;
    assert_eq!(host.stored(), (Some(format!("{base}/v1")), 1), "as typed");

    host.route_implementers(false).await;
    let (child, card) = host.spawned().await;
    assert!(card.is_none());
    let pinned = host.daemon.read(|state| {
        let pin = state.get::<v1::Pin>(&child).expect("pin");
        pin.account_key.clone()
    });
    assert_eq!(pinned, ACCOUNT);

    host.deliver().await;
    assert_eq!(*calls.lock(), ["own"]);
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_changed_address_moves_the_calls_and_the_probe_epoch() {
    let host = Host::new("route-changed");
    let calls = Arc::default();
    let (first, second) = (serve("first", &calls).await, serve("second", &calls).await);
    host.add(&first, None).await;
    host.deliver().await;
    host.update(|row| row.label = "Renamed".into()).await;
    assert_eq!(host.stored(), (Some(first), 1), "a label moves nothing");
    host.update(|row| row.base_url = Some(second.clone())).await;
    assert_eq!(host.stored(), (Some(second), 2));
    host.deliver().await;
    assert_eq!(*calls.lock(), ["first", "second"]);
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_changed_address_invalidates_an_open_card_and_a_standing_grant() {
    let host = Host::new("route-approval");
    host.add(GPU, None).await;
    host.route_implementers(true).await;
    let (_, card) = host.spawned().await;
    let card = card.expect("a gated model asks the owner");
    host.update(|row| row.base_url = Some(MOVED.into())).await;
    let stale = host.approve(&card).await;
    assert_rejected(&stale, v1::IssueCode::RevisionConflict);

    let (_, card) = host.spawned().await;
    let (_, binding) = card.expect("the new address asks again");
    host.grant(binding, ApprovalScope::Mission).await;
    let (_, card) = host.spawned().await;
    assert!(card.is_none(), "the mission grant covers this address");

    host.update(|row| row.base_url = Some(GPU.into())).await;
    let (_, card) = host.spawned().await;
    assert!(card.is_some(), "the grant does not cover another address");
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_disabled_endpoint_is_cleared_until_it_is_enabled_again() {
    let host = Host::new("route-disabled");
    host.add(GPU, None).await;
    host.update(|row| row.enabled = false).await;
    assert_eq!(host.stored(), (None, 2));
    assert!(host.refusal().await.contains("no route endpoint"));
    host.start_with(&Flags::new()).await;
    assert_eq!(host.stored(), (None, 2), "a start leaves it cleared");
    host.update(|row| row.enabled = true).await;
    assert_eq!(host.stored(), (Some(GPU.into()), 3));

    let request = v1::RemoveAccountSourceRequest {
        meta: common::meta(common::local(), 0),
        source_id: ACCOUNT.into(),
    };
    let removed = host.daemon.submit(&owner(), request).await;
    assert_accepted(&removed.expect("remove"));
    assert_eq!(host.stored(), (None, 4));
    host.daemon.shutdown();
}

#[tokio::test]
async fn an_added_endpoint_survives_a_restart_unchanged() {
    let host = Host::new("route-restart");
    host.add(GPU, None).await;
    let before = (host.stored(), host.row().await.generation);
    let host = host.restarted(&Flags::new()).await;
    assert_eq!((host.stored(), host.row().await.generation), before);
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_start_gives_a_row_from_before_this_version_its_endpoint() {
    let host = Host::new("route-upgrade");
    host.add(GPU, None).await;
    let cleared = host.daemon.host(|tx| {
        let meta = tx.internal().accounts.get_mut(ACCOUNT).expect("meta");
        meta.endpoint = None;
        Ok(())
    });
    cleared.await.expect("host").expect("clear");
    let host = host.restarted(&Flags::new()).await;
    assert_eq!(host.stored().0.as_deref(), Some(GPU));
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_flag_wins_and_the_owners_address_returns_without_it() {
    let host = Host::new("route-flag");
    let calls = Arc::default();
    let (own, flagged) = (serve("own", &calls).await, serve("flag", &calls).await);
    host.add(&own, None).await;
    let generation = host.row().await.generation;
    let flag = flags(&flagged);
    let host = host.restarted(&flag).await;
    assert_eq!(host.stored().0, Some(flagged.clone()));
    let row = host.row().await;
    assert_eq!(row.base_url.as_ref(), Some(&own), "the row is the owner's");
    assert_eq!(row.generation, generation + 1, "old approvals are stale");
    host.update(|row| row.label = "Renamed".into()).await;
    assert_eq!(host.stored().0, Some(flagged), "a sync keeps the flag");
    host.deliver().await;

    let host = host.restarted(&Flags::new()).await;
    assert_eq!(host.stored().0, Some(own));
    host.deliver().await;
    assert_eq!(*calls.lock(), ["flag", "own"]);
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_keyed_endpoint_is_refused_with_the_way_out() {
    let host = Host::new("route-keyed");
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.add(GPU, Some(key.clone())).await;
    host.start_with(&Flags::new()).await;
    assert_eq!(host.stored(), (None, 0));
    assert_eq!(
        host.refusal().await,
        "local-v1 account gpu-own has no route endpoint: add one without a key, or start akortd with --route-endpoint"
    );
    host.start_with(&flags(FLAG)).await;
    assert_eq!(host.stored().0.as_deref(), Some(FLAG), "a flag still wins");
    host.start_with(&Flags::new()).await;
    assert_eq!(host.row().await.secret_ref, Some(key), "the key is kept");

    host.update(|row| row.secret_ref = None).await;
    assert_eq!(host.stored().0.as_deref(), Some(GPU));
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.update(|row| row.secret_ref = Some(key)).await;
    assert_eq!(host.stored().0, None, "a key added later clears it");
    host.daemon.shutdown();
}

#[tokio::test]
async fn an_address_that_can_never_route_is_refused_when_added_or_updated() {
    let host = Host::new("route-unsafe");
    for address in ["http://localhost:11434", "http://gpu.example"] {
        let refused = host.submit_add(address, None).await;
        assert_rejected(&refused, v1::IssueCode::InvalidArgument);
    }
    host.add(GPU, None).await;
    let moved = host.submit_update(|row| row.base_url = Some("http://localhost:11434".into()));
    assert_rejected(&moved.await, v1::IssueCode::InvalidArgument);
    assert_eq!(host.row().await.base_url.as_deref(), Some(GPU));
    assert_eq!(host.stored(), (Some(GPU.into()), 1));
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_stored_address_that_can_never_route_is_neither_dispatched_to_nor_updated_in_place() {
    let host = Host::new("route-stored-unsafe");
    host.add(GPU, None).await;
    let stored = host.daemon.host(|tx| {
        tx.sql
            .execute(
                "UPDATE account_sources SET base_url = 'http://localhost:11434', generation = generation + 1 WHERE account_id = ?1",
                [ACCOUNT],
            )
            .map(drop)
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))
    });
    stored.await.expect("host").expect("an unroutable row");
    host.start_with(&Flags::new()).await;
    assert_eq!(host.stored().0, None);
    assert!(host.refusal().await.contains("no route endpoint"));
    let renamed = host.submit_update(|row| row.label = "Renamed".into());
    assert_rejected(&renamed.await, v1::IssueCode::InvalidArgument);
    host.update(|row| row.base_url = Some(GPU.into())).await;
    assert_eq!(host.stored().0.as_deref(), Some(GPU));
    host.daemon.shutdown();
}

/// A start reads the flags and a reconnect clears the account's holds; neither may touch an owner's row.
#[tokio::test]
async fn reconnecting_an_account_or_starting_never_writes_a_flag_into_an_owners_row() {
    let host = Host::new("route-connect");
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.add(GPU, Some(key)).await;
    host.start_with(&flags(FLAG)).await;
    let before = host.row().await;
    for status in [
        Status::AccountStatusDisconnected,
        Status::AccountStatusActive,
    ] {
        assert_accepted(
            &host
                .set_status(ids::HARNESS_LOCAL_V1, ACCOUNT, status)
                .await,
        );
        assert_eq!(host.account_status(ACCOUNT), Some(status as i32));
    }
    assert_eq!(host.row().await, before);
    assert_eq!(host.stored().0.as_deref(), Some(FLAG));
    host.daemon.shutdown();
}

#[tokio::test]
async fn a_flag_is_never_served_for_an_unknown_or_a_disabled_account() {
    let host = Host::new("route-flag-idle");
    let calls = Arc::default();
    let flag = flags(&serve("flag", &calls).await);
    let flagged = flag[ACCOUNT].url.clone();
    host.start_with(&flag).await;
    assert!(host.refusal().await.contains("no route endpoint"));
    let known = |state: &akort_daemon_kernel::state::DaemonState| {
        state.internal.accounts.contains_key(ACCOUNT) || state.get::<v1::Account>(ACCOUNT).is_some()
    };
    assert!(!host.daemon.read(known), "a flag creates no account");

    host.add(GPU, None).await;
    assert_eq!(host.stored().0, Some(flagged.clone()), "added later");
    host.deliver().await;
    host.update(|row| row.enabled = false).await;
    for start in [false, true] {
        if start {
            host.start_with(&flag).await;
        }
        assert_eq!(host.stored().0, None, "start={start}");
        assert!(host.refusal().await.contains("no route endpoint"));
    }
    assert_eq!(*calls.lock(), ["flag"], "nothing was sent while it was off");
    host.update(|row| row.enabled = true).await;
    assert_eq!(host.stored().0, Some(flagged));
    host.deliver().await;
    assert_eq!(*calls.lock(), ["flag", "flag"]);
    host.daemon.shutdown();
}

#[tokio::test]
async fn without_any_route_there_is_a_refusal_and_no_default_port() {
    let host = Host::new("route-none");
    let refused = host.refusal().await;
    assert!(refused.contains("no route endpoint"), "{refused}");
    let bare = LocalOpenAiV1::new(LocalV1Config::default());
    let refused = open_session(&bare).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(message)) if message.contains("no route endpoint")),
        "{refused:?}"
    );
    host.daemon.shutdown();
}
