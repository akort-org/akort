//! An account runs out of quota after a Send was claimed on it: the refusal, the move and the reservation are one decision.

use akort_proto::v1::{AccountLifecycleStatus as Status, ReceiptPhase};

use super::tests::{FixedSpec, Rig, pin_governed, rig};
use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::mission::{IntentClaim, claim_intent};
use crate::pool::{FakeCall, TurnObserver, TurnOutcome};
use crate::state::AccountMeta;

const SPENT: &str = "acct";
const FREE: &str = "acct-free";
const COMMAND: &str = "cmd-1";

struct World {
    rig: Rig,
    /// The first Send of `a1`.
    send: String,
    _cwd: TempDir,
}

impl World {
    async fn new(label: &str) -> Self {
        let world = Self::cold(label).await;
        world.rig.warm().await;
        world
    }

    /// [`Self::new`] before `a1` has any session.
    async fn cold(label: &str) -> Self {
        let cwd = TempDir::new(&format!("{label}-cwd"));
        let rig = rig(label, FixedSpec(Ok(cwd.0.clone()))).await;
        let send = rig.enqueue_command(COMMAND, "hello").await;
        let world = Self {
            rig,
            send,
            _cwd: cwd,
        };
        world.accept_command().await;
        world
    }

    /// Names the command behind the Send and stores its still empty receipt.
    async fn accept_command(&self) {
        let send = self.send.clone();
        self.write(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET payload = CAST(json_set(CAST(payload AS TEXT), '$.actor', 'owner', '$.device_id', 'desk') AS BLOB)
                     WHERE intent_key = ?1",
                    [&send],
                )
                .expect("the command's sender");
            tx.sql
                .execute(
                    "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt,
                       committed_cursor, owner_epoch, command_digest)
                     VALUES ('owner', 'desk', ?1, ?2, 'Send', x'', x'', 0, '0', x'')",
                    params![tx.env, COMMAND],
                )
                .expect("receipt");
        })
        .await;
    }

    async fn write<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> R + Send + 'static,
    ) -> R {
        store::write(&self.rig.daemon, move |tx| Ok(body(tx)))
            .await
            .expect("write")
    }

    async fn free_account(&self, id: &'static str) {
        self.write(move |tx| {
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", id, 1)),
                harness_key: "claude".into(),
                status: Some(Status::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            let own = accounts::SourceBinding::OwnHome;
            accounts::register_source(tx, "claude", id, id, 200, own).expect("source");
            let meta = AccountMeta {
                pool_key: "claude-pool".into(),
                aimd_window: 8,
                aimd_capacity: 8,
                ..Default::default()
            };
            tx.internal().accounts.insert(id.into(), meta);
        })
        .await;
    }

    async fn set_status(&self, id: &'static str, status: Status) {
        self.write(move |tx| {
            let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
            account.status = Some(status as i32);
            tx.put(account);
        })
        .await;
    }

    /// The Send as the outbox worker holds it right after its claim.
    async fn claim(&self) -> AgentDispatch {
        let send = self.send.clone();
        self.write(move |tx| match claim_intent(tx, &send, true) {
            Ok(IntentClaim::Claimed(intent, _)) => intent.dispatch,
            _ => panic!("the Send is not claimable"),
        })
        .await
    }

    fn pin(&self) -> v1::Pin {
        let pin = self
            .rig
            .daemon
            .read(|state| state.get::<v1::Pin>("a1").cloned());
        pin.expect("pin")
    }

    /// The state of every Send of the agent.
    async fn sends(&self) -> Vec<(String, String)> {
        self.write(|tx| {
            let mut rows = tx
                .sql
                .prepare("SELECT intent_key, state FROM outbox WHERE target_id = 'a1' ORDER BY 1")
                .expect("sql");
            rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("sends")
        })
        .await
    }

    fn only_send(&self, state: &str) -> Vec<(String, String)> {
        vec![(self.send.clone(), state.to_owned())]
    }

    async fn receipt(&self) -> v1::Receipt {
        self.write(|tx| {
            crate::storage::lookup_receipt(tx.sql, "owner", "desk", tx.env, COMMAND)
                .expect("readable")
                .expect("the command's receipt")
        })
        .await
    }

    /// The accounts a session was started or resumed on.
    fn launched_on(&self) -> Vec<String> {
        let calls = self.rig.adapter.inner.calls().into_iter();
        calls
            .filter_map(|call| match call {
                FakeCall::Spawn(key) | FakeCall::Resume { key, .. } => Some(key.account_key),
                _ => None,
            })
            .collect()
    }

    /// The Send ran once, on [`FREE`], and its command is completed.
    async fn assert_delivered_once_on_the_free_account(&self) {
        assert_eq!(self.pin().account_key, FREE);
        assert_eq!(self.launched_on(), [FREE]);
        let turns = self.rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].1.attempt.intent_key, self.send);
        let session = ts::get(&self.rig.daemon, &ts::key("a1", "claude", FREE)).await;
        assert_eq!(
            session.session_bind_token.as_deref(),
            Some(turns[0].0.session_bind_token.as_str())
        );
        assert_eq!(self.sends().await, self.only_send("done"));
        let receipt = self.receipt().await;
        assert_eq!(receipt.client_request_id, COMMAND);
        assert_eq!(receipt.phase, Some(ReceiptPhase::Completed as i32));
    }
}

#[tokio::test]
async fn an_account_spent_after_the_claim_hands_the_send_to_a_free_one() {
    let world = World::new("spent-after-claim").await;
    world.free_account(FREE).await;
    let claimed = world.claim().await;
    world.set_status(SPENT, Status::AccountStatusCooldown).await;

    let moved = world.rig.runner.dispatch(claimed).await;

    assert!(
        matches!(moved, Err(DispatchError::Transient(_))),
        "{moved:?}"
    );
    assert!(world.rig.open_attempt_cleared(), "no reservation is left");
    assert_eq!(world.sends().await, world.only_send("pending"));
    assert!(world.rig.adapter.turns().is_empty());
    assert!(
        world.rig.adapter.inner.calls().is_empty(),
        "no provider call"
    );

    assert_eq!(world.rig.drain().await.settled, 1);
    world.assert_delivered_once_on_the_free_account().await;
    assert_eq!(
        world.rig.drain().await.claimed,
        0,
        "nothing is left to send"
    );
}

/// The daemon stops right after the refusal: the next one holds nothing but the store, and must not call it uncertain.
#[tokio::test]
async fn a_crash_after_the_quota_refusal_never_strands_the_send() {
    let world = World::new("spent-then-crash").await;
    let claimed = world.claim().await;
    world.set_status(SPENT, Status::AccountStatusCooldown).await;

    let refused = world.rig.runner.dispatch(claimed).await;

    assert!(
        matches!(refused, Err(DispatchError::NotExecuted(_))),
        "{refused:?}"
    );
    assert!(world.rig.open_attempt_cleared());
    assert_eq!(world.sends().await, world.only_send("claimed"));
    let send = world.send.clone();
    let never_reserved = world
        .write(move |tx| crate::mission::send_never_reserved(tx, &send).expect("claim"))
        .await;
    assert!(never_reserved, "the store proves that it never ran");

    world.free_account(FREE).await;
    let registry = RuntimeTable::empty().with(world.rig.adapter.clone());
    let (daemon, hibernator) = (&world.rig.daemon, &world.rig.hibernator);
    let ledger = Arc::new(TurnLedger::new(daemon.clone()));
    let restarted = PoolRunner::new(daemon.clone(), &registry, hibernator.clone(), ledger);
    let report = daemon
        .drain_agent_outbox_gated(&restarted, hibernator.clone())
        .await
        .expect("drain");
    assert_eq!((report.settled, report.uncertain), (1, 0), "{report:?}");
    world.assert_delivered_once_on_the_free_account().await;
}

#[tokio::test]
async fn a_send_authorized_on_an_earlier_pin_never_moves_the_newer_one() {
    const SECOND: &str = "acct-second";
    let world = World::new("spent-newer-pin").await;
    let claimed = world.claim().await;
    world.free_account(SECOND).await;
    world.free_account(FREE).await;
    pin_governed(&world.rig.daemon, &ts::key("a1", "claude", SECOND)).await;
    for spent in [SPENT, SECOND] {
        world.set_status(spent, Status::AccountStatusCooldown).await;
    }
    let newer = world.pin();

    let stale = world.rig.runner.dispatch(claimed).await;

    assert!(
        matches!(stale, Err(DispatchError::Transient(_))),
        "{stale:?}"
    );
    assert_eq!(world.pin(), newer);
    assert!(world.rig.open_attempt_cleared());
    assert!(world.rig.adapter.turns().is_empty());
}

#[tokio::test]
async fn a_refusal_for_anything_but_quota_moves_nobody() {
    let world = World::new("disabled-after-claim").await;
    world.free_account(FREE).await;
    let claimed = world.claim().await;
    world.set_status(SPENT, Status::AccountStatusDisabled).await;
    let before = world.pin();

    let refused = world.rig.runner.dispatch(claimed).await;

    assert!(
        matches!(refused, Err(DispatchError::NotExecuted(_))),
        "{refused:?}"
    );
    assert_eq!(world.pin(), before);
    assert!(world.rig.open_attempt_cleared());
    assert!(world.rig.adapter.turns().is_empty());
}

/// A drain commanded while a Send launches its session: the Send runs where it was claimed, then the agent moves.
#[tokio::test]
async fn a_forced_drain_waits_for_the_send_in_flight_and_completes_after_its_turn() {
    let world = World::cold("drain-in-flight").await;
    world.free_account(FREE).await;
    world
        .write(|tx| {
            let meta = tx.internal().agents.get_mut("a1").expect("meta");
            meta.turn_settled = true;
        })
        .await;
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
    let before = world.pin();
    let drain = async {
        entered.notified().await;
        let accepted = world
            .write(|tx| {
                let request = v1::SetAccountStatusRequest {
                    account_id: SPENT.into(),
                    harness_id: "claude".into(),
                    status: Some(Status::AccountStatusDraining as i32),
                    drain_policy: Some(v1::AccountDrainPolicy::AccountDrainForceMigratePins as i32),
                    ..Default::default()
                };
                crate::scheduler::set_account_status(tx, &request, None).expect("drained")
            })
            .await;
        release.notify_one();
        accepted
    };
    let both = async { tokio::join!(world.rig.drain(), drain) };
    let (report, accepted) = tokio::time::timeout(std::time::Duration::from_secs(20), both)
        .await
        .expect("the delivery ends");

    let left = accepted.issue.and_then(|issue| issue.blocker_count);
    assert_eq!(left, Some(1), "the command names the agent it waits for");
    assert_eq!(report.settled, 1, "{report:?}");
    assert_eq!(
        world.pin(),
        before,
        "the Send keeps the pin it was claimed on"
    );
    assert_eq!(world.launched_on(), [SPENT]);
    assert_eq!(world.sends().await, world.only_send("done"));
    assert_eq!(world.rig.drain().await.claimed, 0);
    assert_eq!(world.pin(), before, "its turn is still open");

    let turns = world.rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    let attempt = turns[0].1.attempt.clone();
    let ticket = world.rig.ledger.ticket(&attempt.intent_key);
    let bridge = crate::settle::SettlementBridge::new(world.rig.ledger.clone());
    bridge
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;
    if let Some(ticket) = ticket {
        ticket.wait().await;
    }
    assert!(world.rig.open_attempt_cleared());

    world.rig.drain().await;
    assert_eq!(world.pin().account_key, FREE, "the next pass completes it");
    world.rig.enqueue_command("cmd-2", "next").await;
    assert_eq!(world.rig.drain().await.settled, 1);
    assert_eq!(world.launched_on(), [SPENT, FREE]);
    assert_eq!(world.rig.adapter.turns().len(), 2);
}
