//! An account closes, for its quota or anything else, after a Send was claimed on it: the refusal, the move and the reservation are one decision.

use akort_proto::v1::{AccountLifecycleStatus as Status, ReceiptPhase};

use super::tests::{FixedSpec, Rig, pin_governed, rig};
use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::mission::{IntentClaim, claim_intent};
use crate::pool::{FakeCall, NotRun};
use crate::state::AccountMeta;

const SPENT: &str = "acct";
const FREE: &str = "acct-free";
const COMMAND: &str = "cmd-1";

struct World {
    rig: Rig,
    /// The Send `a1` got on [`SPENT`].
    send: String,
    _cwd: TempDir,
}

impl World {
    async fn new(label: &str) -> Self {
        Self::with_session(label, true).await
    }

    /// The agent has never run: its next Send launches its first session.
    async fn cold(label: &str) -> Self {
        Self::with_session(label, false).await
    }

    async fn with_session(label: &str, warm: bool) -> Self {
        let cwd = TempDir::new(&format!("{label}-cwd"));
        let rig = rig(label, FixedSpec(Ok(cwd.0.clone()))).await;
        if warm {
            rig.warm().await;
        }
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

    async fn change(
        &self,
        id: &'static str,
        change: impl FnOnce(&mut v1::Account) + Send + 'static,
    ) {
        self.write(move |tx| {
            let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
            change(&mut account);
            tx.put(account);
        })
        .await;
    }

    async fn set_status(&self, id: &'static str, status: Status) {
        self.change(id, move |account| account.status = Some(status as i32))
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

    /// The refused dispatch left the agent on [`FREE`] with its Send pending, and the next drain runs it there once.
    async fn assert_moved_then_delivered(
        &self,
        refused: Result<DispatchAck, DispatchError>,
        case: &str,
    ) {
        assert!(
            matches!(&refused, Err(DispatchError::Transient(why)) if why.starts_with("moved to another account")),
            "{case}: {refused:?}"
        );
        assert_eq!(self.pin().account_key, FREE, "{case}");
        assert!(self.rig.open_attempt_cleared(), "{case}");
        assert_eq!(self.sends().await, self.only_send("pending"), "{case}");
        assert!(self.rig.adapter.turns().is_empty(), "{case}");
        assert_eq!(self.rig.drain().await.settled, 1, "{case}");
        let turns = self.rig.adapter.turns();
        assert_eq!(turns.len(), 1, "{case}");
        assert_eq!(turns[0].1.attempt.intent_key, self.send, "{case}");
        assert_eq!(self.sends().await, self.only_send("done"), "{case}");
        assert_eq!(self.rig.drain().await.claimed, 0, "{case}");
    }

    /// Dispatches `claimed` and runs `close` while its first session is being launched.
    async fn dispatch_closing(
        &self,
        claimed: AgentDispatch,
        close: Shut,
    ) -> Result<DispatchAck, DispatchError> {
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *self.rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
        let closing = async {
            entered.notified().await;
            self.write(close).await;
            release.notify_one();
        };
        let both = async { tokio::join!(self.rig.runner.dispatch(claimed), closing) };
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), both)
            .await
            .expect("bounded");
        outcome
    }

    /// The Send ran once, on [`FREE`], and its command is completed.
    async fn assert_delivered_once_on_the_free_account(&self) {
        assert_eq!(self.pin().account_key, FREE);
        assert_eq!(self.launched_on(), [FREE]);
        let turns = self.rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].1.attempt.intent_key, self.send);
        // Found by the live pin: a launched session names its harness as provider, which `ts::key` does not.
        let session = self
            .write(|tx| store::live_session(tx, "a1").expect("one session"))
            .await
            .expect("a session of the live pin");
        assert_eq!(session.key.account_key, FREE);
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

type Close = fn(&mut v1::Account);

/// The ways an account closes other than by its quota, and what the owner reads when nobody else takes the message.
const CLOSED: [(&str, Close, &str); 3] = [
    (
        "rejected",
        |account| account.sign_in_required = Some("Sign in again.".into()),
        "The provider rejected the login of account acct. Sign in to acct again, or choose another account for this agent.",
    ),
    (
        "disabled",
        |account| account.status = Some(Status::AccountStatusDisabled as i32),
        "Account acct is disabled. Turn it on again, or choose another account for this agent.",
    ),
    (
        "unhealthy",
        |account| account.health = Some(v1::AccountHealth::Unhealthy as i32),
        "Account acct is unhealthy: its last requests failed. Try again when it has recovered, or choose another account for this agent.",
    ),
];

#[tokio::test]
async fn an_account_closed_after_the_claim_hands_the_send_to_a_free_one() {
    for (label, close, _) in CLOSED {
        let world = World::new(&format!("{label}-after-claim")).await;
        world.free_account(FREE).await;
        let claimed = world.claim().await;
        world.change(SPENT, close).await;

        let moved = world.rig.runner.dispatch(claimed).await;

        assert!(
            matches!(moved, Err(DispatchError::Transient(_))),
            "{label}: {moved:?}"
        );
        assert!(world.rig.open_attempt_cleared(), "{label}");
        assert_eq!(world.sends().await, world.only_send("pending"), "{label}");
        assert_eq!(world.rig.drain().await.settled, 1, "{label}");
        world.assert_delivered_once_on_the_free_account().await;
    }
}

#[tokio::test]
async fn a_closed_account_is_left_before_the_claim_too() {
    for (label, close, _) in CLOSED {
        let world = World::new(&format!("{label}-before-claim")).await;
        world.free_account(FREE).await;
        world.change(SPENT, close).await;
        assert_eq!(world.rig.drain().await.settled, 1, "{label}");
        world.assert_delivered_once_on_the_free_account().await;
    }
}

#[tokio::test]
async fn a_message_nobody_takes_fails_with_the_cause_alone() {
    for (label, close, text) in CLOSED {
        let world = World::new(&format!("{label}-alone")).await;
        world.change(SPENT, close).await;
        let before = world.pin();

        let report = world.rig.drain().await;

        assert_eq!((report.settled, report.failed), (0, 1), "{label}");
        assert_eq!(world.pin(), before, "{label}");
        assert!(world.rig.open_attempt_cleared(), "{label}");
        assert!(world.rig.adapter.turns().is_empty(), "{label}");
        let receipt = world.receipt().await;
        assert_eq!(receipt.phase, Some(ReceiptPhase::Failed as i32), "{label}");
        let provider = receipt.issue.and_then(|issue| issue.provider);
        assert_eq!(provider.expect("reason").reason_code, text);
    }
}

#[tokio::test]
async fn a_draining_account_refuses_the_send_and_keeps_its_agent() {
    for (label, rejected) in [("draining", false), ("draining-rejected", true)] {
        let world = World::new(label).await;
        world.free_account(FREE).await;
        let claimed = world.claim().await;
        world
            .change(SPENT, move |account| {
                account.status = Some(Status::AccountStatusDraining as i32);
                account.sign_in_required = rejected.then(|| "Sign in again.".to_owned());
            })
            .await;
        let before = world.pin();

        let refused = world.rig.runner.dispatch(claimed).await;

        let expected = "Account acct takes no new work but keeps its agents. Resume the account, or choose another account for this agent.";
        assert!(
            matches!(&refused, Err(DispatchError::NotExecuted(reason)) if reason == expected),
            "{label}: {refused:?}"
        );
        assert_eq!(world.pin(), before, "{label}");
        assert_eq!(world.sends().await, world.only_send("claimed"), "{label}");
        assert!(world.rig.open_attempt_cleared(), "{label}");
        assert!(world.rig.adapter.turns().is_empty(), "{label}");
    }
}

type Shut = fn(&mut Tx);

fn edit_spent(tx: &mut Tx, edit: impl FnOnce(&mut v1::Account)) {
    let mut account = tx.get::<v1::Account>(SPENT).cloned().expect("account");
    edit(&mut account);
    tx.put(account);
}

fn disable(tx: &mut Tx) {
    edit_spent(tx, |account| {
        account.status = Some(Status::AccountStatusDisabled as i32)
    });
}

fn reject(tx: &mut Tx) {
    edit_spent(tx, |account| {
        account.sign_in_required = Some("Sign in again.".into())
    });
}

/// Leaves the account without its source row, which no command does.
fn remove_source(tx: &mut Tx) {
    crate::storage::commit_check::expect_silent_change(tx);
    let guard = "SELECT sql FROM sqlite_master WHERE name = 'account_sources_never_deleted'";
    let guard: String = tx
        .sql
        .query_row(guard, [], |row| row.get(0))
        .expect("guard");
    tx.sql
        .execute_batch(&format!(
            "DROP TRIGGER account_sources_never_deleted;
             DELETE FROM account_sources WHERE account_id = '{SPENT}'; {guard};"
        ))
        .expect("source removed");
}

/// What closes an account under an agent without a session, and what the owner reads when nobody else takes the message.
const SHUT: [(&str, Shut, &str); 3] = [
    (
        "disabled",
        disable,
        "Account acct is disabled. Turn it on again, or choose another account for this agent.",
    ),
    (
        "sourceless",
        remove_source,
        "Account acct no longer exists. Choose another account for this agent.",
    ),
    (
        "rejected",
        reject,
        "The provider rejected the login of account acct. Sign in to acct again, or choose another account for this agent.",
    ),
];

#[tokio::test]
async fn a_cold_agent_leaves_an_account_closed_after_the_claim_before_any_launch() {
    for (label, close, _) in SHUT {
        let world = World::cold(&format!("cold-{label}")).await;
        world.free_account(FREE).await;
        let claimed = world.claim().await;
        world.write(close).await;
        let refused = world.rig.runner.dispatch(claimed).await;
        assert_eq!(world.launched_on(), Vec::<String>::new(), "{label}");
        world.assert_moved_then_delivered(refused, label).await;
        world.assert_delivered_once_on_the_free_account().await;
    }
}

#[tokio::test]
async fn a_cold_agent_nobody_admits_is_refused_with_the_cause_before_any_launch() {
    for (label, close, text) in SHUT {
        let world = World::cold(&format!("cold-{label}-alone")).await;
        let claimed = world.claim().await;
        world.write(close).await;
        let before = world.pin();
        let refused = world.rig.runner.dispatch(claimed).await;
        assert!(
            matches!(&refused, Err(DispatchError::NotExecuted(why)) if why == text),
            "{label}: {refused:?}"
        );
        assert_eq!(world.pin(), before, "{label}");
        assert_eq!(world.sends().await, world.only_send("claimed"), "{label}");
        assert!(world.rig.open_attempt_cleared(), "{label}");
        assert_eq!(world.launched_on(), Vec::<String>::new(), "{label}");
    }
}

#[tokio::test]
async fn a_cold_agent_stays_on_a_draining_account() {
    let world = World::cold("cold-draining").await;
    world.free_account(FREE).await;
    let claimed = world.claim().await;
    world.set_status(SPENT, Status::AccountStatusDraining).await;
    let before = world.pin();
    let refused = world.rig.runner.dispatch(claimed).await;
    assert!(
        matches!(&refused, Err(DispatchError::NotExecuted(why)) if why.contains("keeps its agents")),
        "{refused:?}"
    );
    assert_eq!(world.pin(), before);
    assert_eq!(world.sends().await, world.only_send("claimed"));
    assert_eq!(world.launched_on(), Vec::<String>::new());
}

/// The launch is refused because the account closed meanwhile, as an adapter that reads the account's row does.
#[tokio::test]
async fn an_account_that_closes_during_the_launch_is_left_too() {
    for (label, close, _) in SHUT {
        let world = World::cold(&format!("closing-{label}")).await;
        world.free_account(FREE).await;
        let claimed = world.claim().await;
        let refusal = PoolError::LaunchRefused("the account cannot be used".into());
        world.rig.adapter.inner.fail_next_launch(refusal);
        let refused = world.dispatch_closing(claimed, close).await;
        assert_eq!(world.rig.adapter.inner.launch_specs().len(), 1, "{label}");
        world.assert_moved_then_delivered(refused, label).await;
    }
}

#[tokio::test]
async fn an_account_that_closes_during_the_launch_refuses_with_the_cause_when_nobody_admits() {
    for (label, close, text) in SHUT {
        let world = World::cold(&format!("closing-{label}-alone")).await;
        let claimed = world.claim().await;
        let before = world.pin();
        let refusal = PoolError::LaunchRefused("the account cannot be used".into());
        world.rig.adapter.inner.fail_next_launch(refusal);
        let refused = world.dispatch_closing(claimed, close).await;
        assert!(
            matches!(&refused, Err(DispatchError::NotExecuted(why)) if why == text),
            "{label}: {refused:?}"
        );
        assert_eq!(world.pin(), before, "{label}");
        assert_eq!(world.sends().await, world.only_send("claimed"), "{label}");
    }
}

/// The session came up before the account was judged again: the gate decides, as for a warm agent.
#[tokio::test]
async fn an_account_that_closes_during_a_launch_that_succeeds_is_left_at_the_gate() {
    let world = World::cold("closing-launched").await;
    world.free_account(FREE).await;
    let claimed = world.claim().await;
    let refused = world.dispatch_closing(claimed, disable).await;
    world.assert_moved_then_delivered(refused, "launched").await;
}

/// The runtime may still run, so the agent is held where it is and nothing is sent elsewhere.
#[tokio::test]
async fn a_launch_of_unknown_outcome_on_a_closing_account_moves_nobody() {
    let world = World::cold("closing-unknown").await;
    world.free_account(FREE).await;
    let claimed = world.claim().await;
    let before = world.pin();
    let unknown = PoolError::Launch("exit status unknown".into());
    world.rig.adapter.inner.fail_next_launch(unknown);
    let refused = world.dispatch_closing(claimed, disable).await;
    assert!(
        matches!(&refused, Err(DispatchError::Transient(why)) if !why.starts_with("moved")),
        "{refused:?}"
    );
    assert_eq!(world.pin(), before);
    assert_eq!(world.rig.drain().await.claimed, 0, "the hold keeps it");
    assert_eq!(world.pin(), before);
    assert!(world.rig.adapter.turns().is_empty());
}

#[tokio::test]
async fn a_launch_refused_for_another_reason_still_fails_the_send_once() {
    for (label, refusal) in [
        (
            "refused",
            PoolError::LaunchRefused("no such program".into()),
        ),
        (
            "never-ran",
            PoolError::NeverRan(NotRun::KeptFailing("claude".into())),
        ),
    ] {
        let world = World::cold(&format!("open-{label}")).await;
        world.free_account(FREE).await;
        let before = world.pin();
        let expected = refusal.to_string();
        world.rig.adapter.inner.fail_next_launch(refusal);
        let report = world.rig.drain().await;
        assert_eq!((report.settled, report.failed), (0, 1), "{label}");
        assert_eq!(world.pin(), before, "{label}");
        let receipt = world.receipt().await;
        assert_eq!(receipt.phase, Some(ReceiptPhase::Failed as i32), "{label}");
        let provider = receipt.issue.and_then(|issue| issue.provider);
        assert_eq!(provider.expect("reason").reason_code, expected);
        assert_eq!(world.rig.drain().await.claimed, 0, "{label}");
        assert_eq!(world.rig.adapter.inner.launch_specs().len(), 1, "{label}");
    }
}
