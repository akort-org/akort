//! An account no CLI can use takes no Send: a new one finds "no account", never "busy", and a warm session gets no turn.

use std::sync::Arc;

use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_harness::hibernation::{Hibernator, Reconciled};
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::{SettlementBridge, TurnLedger};
use akort_daemon_kernel::error::{NO_ROUTE_REASON, ROUTES_BUSY_REASON};
use akort_daemon_kernel::session::{RuntimeClass, SessionKey};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_routing::routing::accounts;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1::{self, AccountLifecycleStatus as Status, SendDeliveryMode as Mode};
use akort_providers::pool::{FakeAdapter, LaunchSpec};
use akort_providers::registry::RuntimeTable;

use super::chat_ux_trio_r2_recheck::Rig;
use super::send_auto_pin::{
    connect_only, create, create_unpinned, host, markers, reason, route_of, send,
};
use crate::common::{self, TestDir, assert_accepted, assert_rejected, clock};

const PROXIED: &str = "codex-proxied";

#[tokio::test]
async fn a_proxied_account_is_neither_busy_nor_a_route() {
    let dir = TestDir::new("auto-pin-proxied");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    connect_only(&d, &[ids::HARNESS_CODEX]).await;
    let set = async |key: &'static str, status: Status| {
        host(&d, move |tx| {
            let mut account = tx.get::<v1::Account>(key).cloned().unwrap();
            account.status = Some(status as i32);
            tx.put(account);
        })
        .await;
    };
    set(ids::ACCOUNT_NORTH, Status::AccountStatusDisabled).await;
    set(ids::ACCOUNT_CODEX_STUDIO, Status::AccountStatusDisabled).await;
    set(ids::ACCOUNT_CODEX_TEAM, Status::AccountStatusCooldown).await;
    let busy = send(&d, &thread, None, false).await;
    assert_eq!(
        reason(&busy),
        ROUTES_BUSY_REASON,
        "a Local account cools down"
    );
    set(ids::ACCOUNT_CODEX_TEAM, Status::AccountStatusDisabled).await;

    host(&d, |tx| {
        let inserted = tx.sql().execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', 'org-proxied', 'cliproxy', 0, 1, 'cliproxy', 'https://proxy.example',
               'keychain:akort/account/codex/codex-proxied/api-key', 1, 1)",
            [PROXIED],
        );
        assert_eq!(inserted.unwrap(), 1);
        let row = accounts::get(tx.sql(), PROXIED).unwrap().unwrap();
        accounts::sync_routable_account_in_tx(tx, &row);
    })
    .await;
    for status in [Status::AccountStatusActive, Status::AccountStatusCooldown] {
        set(PROXIED, status).await;
        let refused = send(&d, &thread, None, false).await;
        assert_rejected(&refused, v1::IssueCode::GateBlocked);
        assert_eq!(reason(&refused), NO_ROUTE_REASON, "{status:?}");
        assert_eq!(route_of(&d, &thread.agent), None);
    }
}

/// A machine on which every recorded process still runs.
struct Alive;

impl ProcessHost for Alive {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
        Liveness::Alive
    }
}

impl LaunchSpecSource for Alive {
    fn launch_spec(&self, _: &DaemonState, _: &SessionKey) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..Default::default()
        })
    }
}

/// The runtime of a restarted daemon, whose provider sessions outlived the old one in `adapter`.
fn restarted(d: &Arc<AkortDaemon>, adapter: Arc<FakeAdapter>) -> Rig {
    let table = RuntimeTable::empty().with(adapter.clone());
    let sampler = Arc::new(FakeSampler::new(10.0));
    let hibernator = Hibernator::new(d.clone(), sampler, clock(), Arc::new(Alive))
        .with_registry(&table)
        .with_launch_specs(Arc::new(Alive));
    let hibernator = Arc::new(hibernator);
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let runner = PoolRunner::new(d.clone(), &table, hibernator.clone(), ledger.clone());
    Rig(d.clone(), adapter, hibernator, ledger, runner)
}

fn codex_rig(d: &Arc<AkortDaemon>) -> Rig {
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let observer = Arc::new(SettlementBridge::new(ledger.clone()));
    let adapter = FakeAdapter::new(ids::HARNESS_CODEX, RuntimeClass::Multiplexed);
    let adapter = Arc::new(adapter.with_observer(observer));
    let table = RuntimeTable::empty().with(adapter.clone());
    let sampler = Arc::new(FakeSampler::new(10.0));
    let hibernator = Hibernator::new(d.clone(), sampler, clock(), Arc::new(Alive))
        .with_registry(&table)
        .with_launch_specs(Arc::new(Alive));
    let hibernator = Arc::new(hibernator);
    let runner = PoolRunner::new(d.clone(), &table, hibernator.clone(), ledger.clone());
    Rig(d.clone(), adapter, hibernator, ledger, runner)
}

#[tokio::test]
async fn a_warm_session_that_outlived_a_restart_gets_no_new_turn_on_a_proxied_account() {
    let dir = TestDir::new("warm-proxied");
    let d = common::open_seeded(&dir, clock());
    connect_only(&d, &[ids::HARNESS_CODEX]).await;
    let thread = create(&d).await;
    assert_accepted(&send(&d, &thread, None, false).await);
    let rig = codex_rig(&d);
    rig.drain().await;
    rig.settle(&thread.agent).await;
    let adapter = rig.1.clone();
    assert_eq!(adapter.delivered_turns().len(), 1);

    let agent = thread.agent.clone();
    host(&d, move |tx| {
        let pin = tx.get::<v1::Pin>(&agent).unwrap();
        assert_eq!(
            pin.route.as_ref().map(|r| r.harness_key.as_str()),
            Some(ids::HARNESS_CODEX)
        );
        let account = pin.account_key.clone();
        let changed = tx.sql().execute(
            "UPDATE account_sources SET source_kind = 'cliproxy', refresh_owner = 'cliproxy', home_path = NULL,
               home_dev = NULL, home_ino = NULL, home_chain_pins = NULL, base_url = 'https://proxy.example',
               secret_ref = 'keychain:akort/account/codex/' || account_id || '/api-key', generation = generation + 1
             WHERE account_id = ?1",
            [&account],
        );
        assert_eq!(changed.unwrap(), 1);
    })
    .await;
    drop(rig);
    common::shutdown(d);

    let d = common::open_seeded(&dir, clock());
    let rig = restarted(&d, adapter);
    let boot = rig.2.reconcile_on_boot().await.expect("boot");
    assert!(
        matches!(boot.as_slice(), [(_, Reconciled::WarmReattached)]),
        "the warm session reattaches: {boot:?}"
    );
    let kept = send(&d, &thread, Some(Mode::Queue), false).await;
    assert_accepted(&kept);
    let id = kept.result.expect("queue item").id;
    let mut failed = 0;
    for _ in 0..3 {
        let report = d.drain_agent_outbox_gated(&rig.4, rig.2.clone()).await;
        failed += report.unwrap().failed;
    }
    assert_eq!(failed, 1, "refused once, never retried in a loop");
    assert_eq!(rig.1.delivered_turns().len(), 1, "no new turn");
    let item = d.read(|s| s.get::<v1::QueueItem>(&id).cloned());
    let item = item.expect("the message stays in the queue");
    assert!(item.held && item.claim_id.is_none(), "{item:?}");
    let shown = markers(&d, &thread.thread);
    let why = "the account is reached through CLIProxy, which codex agents cannot use yet. Choose another account for this agent.";
    assert_eq!(
        shown.iter().filter(|marker| marker.contains(why)).count(),
        1,
        "{shown:?}"
    );
    d.shutdown();
}
