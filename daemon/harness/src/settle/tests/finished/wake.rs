//! Passes of the flusher, one at a time in paused time: what a turn's end writes at once and what waits for the tick.

use std::future::Future;
use std::pin::pin;
use std::task::Poll;

use super::*;
use crate::settle::ledger::Flusher;

const FAILING: &str = "peer-failing";
const STREAMING: &str = "peer-streaming";

/// Drives `fut` without letting the runtime go idle, which would advance paused time.
async fn without_advancing<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(out) = fut.as_mut().poll(cx) {
            return Poll::Ready(out);
        }
        assert!(std::time::Instant::now() < deadline, "not done in time");
        std::thread::sleep(Duration::from_millis(1));
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

async fn pass(flusher: &mut Flusher) -> TickReport {
    without_advancing(flusher.pass()).await.expect("ledger")
}

/// Asserts that no pass is due, so none can even start.
async fn assert_idle(flusher: &mut Flusher) {
    let mut due = pin!(flusher.due());
    let waits = std::future::poll_fn(|cx| Poll::Ready(due.as_mut().poll(cx).is_pending())).await;
    assert!(waits, "a pass is due");
}

/// Asserts that nothing is due for the rest of the interval, then moves to its tick.
async fn advance_to_tick(flusher: &mut Flusher) {
    assert_idle(flusher).await;
    tokio::time::advance(TICK - Duration::from_millis(1)).await;
    assert_idle(flusher).await;
    tokio::time::advance(Duration::from_millis(1)).await;
}

/// A rig and its flusher right after a tick.
async fn rig(label: &str) -> (FinishedRig, Flusher) {
    let rig = without_advancing(FinishedRig::new(label)).await;
    let mut flusher = rig.ledger.flusher();
    assert_eq!(pass(&mut flusher).await, TickReport::default());
    (rig, flusher)
}

async fn begin(rig: &FinishedRig, turn_id: &str, generation: u64) -> TurnAttempt {
    without_advancing(rig.begin_turn(turn_id, generation)).await
}

/// A started turn of another agent in the same ledger.
async fn begin_peer(rig: &FinishedRig, agent: &'static str) -> TurnAttempt {
    let turn_id = format!("turn-{agent}");
    let attempt = TurnAttempt {
        intent_key: format!("intent-{agent}"),
        turn_id: turn_id.clone(),
        turn_generation: 1,
    };
    without_advancing(rig.host_ok(move |tx| {
        let meta = agent_meta(&turn_id, 1, false);
        tx.internal().agents.insert(agent.into(), meta);
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", agent, 1)),
            thread_id: format!("thread-{agent}"),
            title: "Peer".into(),
            role_key: "worker".into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", agent, 1)),
            agent_id: agent.into(),
            generation: PIN_GEN,
            account_key: "acct-1".into(),
            ..Default::default()
        });
        Ok(())
    }))
    .await;
    rig.ledger.expect(agent, &attempt, PIN_GEN);
    rig.ledger.started(&attempt.intent_key).await;
    attempt
}

async fn push(rig: &FinishedRig, agent: &str, attempt: &TurnAttempt, text: &str) {
    let text = Output::Text(text.to_owned());
    rig.ledger.push_output(agent, attempt, text).await;
}

fn stored_text(rig: &FinishedRig, agent: &str) -> String {
    rig.daemon
        .transcript_rows(&format!("thread-{agent}"))
        .expect("rows")
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(segment)) => Some(segment.text),
            _ => None,
        })
        .collect()
}

/// Polls `running` until its write waits for the held writer, ends ROOT's `attempt`, then lets the writer go on.
async fn end_during<F: Future>(rig: &FinishedRig, attempt: &TurnAttempt, running: F) -> F::Output {
    let (release, held) = std::sync::mpsc::channel();
    let writer = rig.host_ok(move |_| {
        held.recv_timeout(Duration::from_secs(5)).expect("released");
        Ok(())
    });
    let end = async {
        rig.ledger.settled(ROOT, attempt, TurnOutcome::Completed);
        release.send(()).expect("writer waits");
    };
    let all = async { tokio::join!(biased; writer, running, end) };
    without_advancing(all).await.1
}

async fn exec(rig: &FinishedRig, sql: &'static str) {
    without_advancing(rig.host_ok(move |tx| {
        tx.sql.execute_batch(sql).expect("trigger");
        Ok(())
    }))
    .await;
}

fn settled(attempt: &TurnAttempt) -> Vec<(String, Settled)> {
    vec![(attempt.intent_key.clone(), Settled::Settled)]
}

#[tokio::test(start_paused = true)]
async fn an_end_after_the_last_tick_is_stored_without_advancing_time() {
    let (rig, mut flusher) = rig("fin-wake-end").await;
    let attempt = begin(&rig, "turn-end", 1).await;
    push(&rig, ROOT, &attempt, "hello").await;
    assert_idle(&mut flusher).await;

    let before = tokio::time::Instant::now();
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(before.elapsed(), Duration::ZERO);
    assert_eq!(stored_text(&rig, ROOT), "hello");
    rig.assert_root_waiting_settled();
    assert_idle(&mut flusher).await;
}

#[tokio::test(start_paused = true)]
async fn an_end_before_its_start_is_stored_once_the_start_arrives() {
    let (rig, mut flusher) = rig("fin-wake-start").await;
    let attempt = begin(&rig, "turn-start", 1).await;
    rig.ledger.expect(ROOT, &attempt, PIN_GEN);
    push(&rig, ROOT, &attempt, "ordered").await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await, TickReport::default());

    rig.ledger.started(&attempt.intent_key).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(stored_text(&rig, ROOT), "ordered");
}

#[tokio::test(start_paused = true)]
async fn a_hundred_text_pieces_inside_one_tick_make_one_transaction() {
    let (rig, mut flusher) = rig("fin-wake-batch").await;
    let attempt = begin(&rig, "turn-batch", 1).await;
    let pieces: Vec<String> = (0..100).map(|i| format!("p{i}-")).collect();
    for piece in &pieces {
        push(&rig, ROOT, &attempt, piece).await;
        assert_idle(&mut flusher).await;
    }
    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.transactions, 1);
    assert_eq!(stored_text(&rig, ROOT), pieces.concat());
    assert_idle(&mut flusher).await;
}

#[tokio::test(start_paused = true)]
async fn with_the_signal_lost_the_next_tick_stores_the_end() {
    let (rig, mut flusher) = rig("fin-wake-lost").await;
    let attempt = begin(&rig, "turn-lost", 1).await;
    push(&rig, ROOT, &attempt, "late").await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    without_advancing(flusher.wake.notified()).await;

    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(stored_text(&rig, ROOT), "late");
}

#[tokio::test(start_paused = true)]
async fn a_failed_end_is_retried_on_the_tick_only() {
    let (rig, mut flusher) = rig("fin-wake-retry").await;
    let attempt = begin(&rig, "turn-retry", 1).await;
    without_advancing(rig.set_settle_fault_trigger(true)).await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    let failed = pass(&mut flusher).await;
    assert_eq!(failed.faults, vec![attempt.intent_key.clone()]);
    assert!(failed.terminals.is_empty());

    without_advancing(rig.set_settle_fault_trigger(false)).await;
    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
}

#[tokio::test(start_paused = true)]
async fn an_end_does_not_retry_its_own_failed_text_before_the_tick() {
    let (rig, mut flusher) = rig("fin-wake-failed-text").await;
    let attempt = begin(&rig, "turn-failed-text", 1).await;
    exec(
        &rig,
        "CREATE TRIGGER fail_text BEFORE INSERT ON transcript_items \
         BEGIN SELECT RAISE(ABORT, 'injected text fault'); END;",
    )
    .await;
    push(&rig, ROOT, &attempt, "kept").await;
    advance_to_tick(&mut flusher).await;
    let failed = pass(&mut flusher).await;
    assert_eq!(failed.faults, vec![attempt.intent_key.clone()]);

    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    assert_eq!(pass(&mut flusher).await, TickReport::default());
    exec(&rig, "DROP TRIGGER fail_text;").await;
    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(stored_text(&rig, ROOT), "kept");
}

#[tokio::test(start_paused = true)]
async fn after_a_whole_rollback_an_end_waits_for_the_tick() {
    let (rig, mut flusher) = rig("fin-wake-rollback").await;
    let first = begin(&rig, "turn-rollback", 1).await;
    let second = begin_peer(&rig, STREAMING).await;
    rig.daemon.shutdown();
    rig.ledger.settled(ROOT, &first, TurnOutcome::Completed);
    assert!(pass(&mut flusher).await.failed);

    let outcome = TurnOutcome::Completed;
    rig.ledger.settled(STREAMING, &second, outcome);
    assert_eq!(pass(&mut flusher).await, TickReport::default());
    advance_to_tick(&mut flusher).await;
    assert!(pass(&mut flusher).await.failed);
}

#[tokio::test(start_paused = true)]
async fn an_end_during_a_drain_that_rolls_back_waits_for_the_tick() {
    let (rig, mut flusher) = rig("fin-wake-drain").await;
    let attempt = begin(&rig, "turn-drain", 1).await;
    // A deferred foreign key fails COMMIT after every savepoint succeeds.
    exec(
        &rig,
        "CREATE TRIGGER fail_commit AFTER INSERT ON transcript_items BEGIN \
         INSERT OR IGNORE INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) \
         VALUES ('__fail_commit__', 'obs', 'fail', 0, 0, 0); END;",
    )
    .await;
    push(&rig, ROOT, &attempt, "kept").await;
    let drained = end_during(&rig, &attempt, rig.ledger.flush_durably()).await;
    assert!(!drained, "the drain rolled back");
    exec(&rig, "DROP TRIGGER fail_commit;").await;

    assert_eq!(pass(&mut flusher).await, TickReport::default());
    assert_eq!(stored_text(&rig, ROOT), "");
    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(stored_text(&rig, ROOT), "kept");
}

#[tokio::test(start_paused = true)]
async fn ends_of_one_agent_neither_retry_nor_flush_another() {
    let (rig, mut flusher) = rig("fin-wake-others").await;
    rig.ledger.set_outage_terminal(Arc::new(|_, _| {
        Err(crate::error::issue(v1::IssueCode::Unsupported))
    }));
    let failing = begin_peer(&rig, FAILING).await;
    let signal = ProviderSignal {
        network_failure: true,
        ..Default::default()
    };
    rig.ledger.record_provider_signal(FAILING, &failing, signal);
    let outcome = TurnOutcome::Completed;
    rig.ledger.settled(FAILING, &failing, outcome);
    assert_eq!(
        pass(&mut flusher).await.faults,
        vec![failing.intent_key.clone()]
    );
    // The hold is the only write of this row from here on.
    exec(
        &rig,
        "CREATE TRIGGER fail_hold BEFORE INSERT ON state_snapshots WHEN NEW.key = 'agents/peer-failing' \
         BEGIN SELECT RAISE(ABORT, 'injected hold fault'); END;",
    )
    .await;
    let streaming = begin_peer(&rig, STREAMING).await;
    push(&rig, STREAMING, &streaming, "streamed").await;

    // Enough passes to quarantine the failing turn if each of them retried it.
    for generation in 1..=u64::from(POISON_AFTER + HOLD_ATTEMPTS) {
        let attempt = begin(&rig, &format!("turn-{generation}"), generation).await;
        rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
        let report = pass(&mut flusher).await;
        assert_eq!(report.terminals, settled(&attempt));
        assert!(report.faults.is_empty());
        assert_eq!(stored_text(&rig, STREAMING), "");
    }

    for _ in 0..HOLD_ATTEMPTS {
        assert!(!rig.ledger.quarantined(FAILING));
        advance_to_tick(&mut flusher).await;
        let report = pass(&mut flusher).await;
        assert_eq!(report.faults, vec![failing.intent_key.clone()]);
        assert_eq!(stored_text(&rig, STREAMING), "streamed");
    }
    assert!(rig.ledger.quarantined(FAILING));
}

#[tokio::test(start_paused = true)]
async fn an_end_during_a_pass_gets_one_pass_and_the_rest_waits_for_the_tick() {
    let (rig, mut flusher) = rig("fin-wake-during").await;
    let attempt = begin(&rig, "turn-during", 1).await;
    let text = "x".repeat(2 * TICK_BYTES + 1);
    push(&rig, ROOT, &attempt, &text).await;
    advance_to_tick(&mut flusher).await;

    let running = end_during(&rig, &attempt, flusher.pass()).await;
    assert!(running.expect("ledger").terminals.is_empty());
    assert_eq!(stored_text(&rig, ROOT).len(), TICK_BYTES);

    assert!(pass(&mut flusher).await.terminals.is_empty());
    assert_eq!(stored_text(&rig, ROOT).len(), 2 * TICK_BYTES);

    advance_to_tick(&mut flusher).await;
    assert_eq!(pass(&mut flusher).await.terminals, settled(&attempt));
    assert_eq!(stored_text(&rig, ROOT), text);
}
