//! When a runtime hears that output it still keeps is written.

use std::future::Future;
use std::pin::{Pin, pin};
use std::task::Poll;

use super::*;
use crate::pool::TurnObserver;
use crate::transcript::TranscriptBridge;

const LIMIT: Duration = Duration::from_secs(20);

/// A turn whose dispatch is not committed yet, with `text` already buffered.
async fn held(rig: &FinishedRig, ledger: &TurnLedger, text: &str) -> TurnAttempt {
    let attempt = rig.begin_turn("turn-written", 1).await;
    ledger.expect(ROOT, &attempt, PIN_GEN);
    let text = Output::Text(text.to_owned());
    ledger.push_output(ROOT, &attempt, text).await;
    assert!(!ledger.flush_agent_durably(ROOT).await, "held");
    attempt
}

async fn is_done<F: Future<Output = ()> + ?Sized>(mut written: Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| Poll::Ready(written.as_mut().poll(cx).is_ready())).await
}

async fn done_in_time(written: impl Future<Output = ()>) {
    tokio::time::timeout(LIMIT, written)
        .await
        .expect("signalled");
}

fn stored_text(rig: &FinishedRig) -> String {
    let rows = rig.daemon.transcript_rows(&format!("thread-{ROOT}"));
    rows.expect("rows")
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(segment)) => Some(segment.text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn output_from_before_the_start_is_signalled_after_its_commit_and_not_before() {
    let rig = FinishedRig::new("fin-written-start").await;
    let attempt = held(&rig, &rig.ledger, "early").await;
    let mut written = pin!(rig.ledger.agent_written(ROOT));
    assert!(!is_done(written.as_mut()).await);
    rig.ledger.started(&attempt.intent_key).await;
    assert!(!is_done(written.as_mut()).await, "started, not written");

    let (release, blocked) = std::sync::mpsc::channel();
    let writer = rig.host_ok(move |_| {
        blocked.recv_timeout(LIMIT).expect("released");
        Ok(())
    });
    let before_the_commit = async {
        assert!(!is_done(written.as_mut()).await, "not committed yet");
        release.send(()).expect("the writer waits");
    };
    let ((), report, ()) = tokio::join!(biased; writer, rig.ledger.tick(), before_the_commit);
    assert_eq!(report.writes.segments, 1);
    done_in_time(written).await;
    assert_eq!(stored_text(&rig), "early");
}

#[tokio::test]
async fn a_failed_write_is_signalled_only_by_the_pass_that_repeats_it() {
    let rig = FinishedRig::new("fin-written-failed").await;
    let attempt = held(&rig, &rig.ledger, "kept").await;
    let mut written = pin!(rig.ledger.agent_written(ROOT));
    assert!(!is_done(written.as_mut()).await);
    rig.ledger.started(&attempt.intent_key).await;
    let exec = |sql: &'static str| {
        rig.host_ok(move |tx| {
            tx.sql.execute_batch(sql).expect("trigger");
            Ok(())
        })
    };
    exec(
        "CREATE TRIGGER fail_text BEFORE INSERT ON transcript_items \
         BEGIN SELECT RAISE(ABORT, 'injected text fault'); END;",
    )
    .await;
    let failed = rig.ledger.tick().await;
    assert_eq!(failed.faults, vec![attempt.intent_key.clone()]);
    assert!(!is_done(written.as_mut()).await, "the write failed");

    exec("DROP TRIGGER fail_text;").await;
    assert!(rig.ledger.tick().await.faults.is_empty());
    done_in_time(written).await;
    assert_eq!(stored_text(&rig), "kept");
}

/// Neither a waiter from before the drop nor one that starts after it is signalled; the next flush decides.
async fn assert_only_a_flush_decides(
    ledger: &TurnLedger,
    mut before: Pin<&mut impl Future<Output = ()>>,
) {
    assert!(!is_done(before.as_mut()).await, "dropped, not written");
    let mut after = pin!(ledger.agent_written(ROOT));
    assert!(!is_done(after.as_mut()).await, "dropped before the wait");
    assert!(ledger.flush_agent_durably(ROOT).await);
}

#[tokio::test]
async fn forgotten_output_is_not_signalled_and_later_output_is() {
    let rig = FinishedRig::new("fin-written-forgotten").await;
    let attempt = held(&rig, &rig.ledger, "forgotten").await;
    let mut written = pin!(rig.ledger.agent_written(ROOT));
    assert!(!is_done(written.as_mut()).await);
    rig.ledger.forget(&attempt.intent_key);
    assert_only_a_flush_decides(&rig.ledger, written).await;

    let next = held(&rig, &rig.ledger, "next").await;
    rig.ledger.started(&next.intent_key).await;
    rig.ledger.tick().await;
    done_in_time(rig.ledger.agent_written(ROOT)).await;
    assert_eq!(stored_text(&rig), "next");
}

#[tokio::test]
async fn output_of_a_replaced_entry_is_not_signalled_even_when_the_new_one_is_written() {
    let rig = FinishedRig::new("fin-written-replaced").await;
    let attempt = held(&rig, &rig.ledger, "replaced").await;
    let mut written = pin!(rig.ledger.agent_written(ROOT));
    assert!(!is_done(written.as_mut()).await);
    rig.ledger.expect(ROOT, &attempt, PIN_GEN);
    assert!(!is_done(written.as_mut()).await, "replaced, not written");

    let text = Output::Text("new".into());
    rig.ledger.push_output(ROOT, &attempt, text).await;
    rig.ledger.started(&attempt.intent_key).await;
    assert_eq!(rig.ledger.tick().await.writes.segments, 1);
    assert_eq!(stored_text(&rig), "new");
    assert_only_a_flush_decides(&rig.ledger, written).await;
}

#[tokio::test]
async fn quarantined_output_is_not_signalled() {
    let rig = FinishedRig::new("fin-written-quarantined").await;
    rig.ledger.set_outage_terminal(Arc::new(|_, _| {
        Err(crate::error::issue(v1::IssueCode::Unsupported))
    }));
    let attempt = held(&rig, &rig.ledger, "lost").await;
    rig.host_ok(|tx| {
        tx.sql
            .execute_batch(
                "CREATE TRIGGER fail_hold BEFORE INSERT ON state_snapshots \
                 WHEN NEW.key = 'agents/root-fin' \
                 BEGIN SELECT RAISE(ABORT, 'injected hold fault'); END;",
            )
            .expect("trigger");
        Ok(())
    })
    .await;
    let signal = ProviderSignal {
        network_failure: true,
        ..Default::default()
    };
    rig.ledger.record_provider_signal(ROOT, &attempt, signal);
    rig.ledger.started(&attempt.intent_key).await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    let mut written = pin!(rig.ledger.agent_written(ROOT));
    for _ in 0..POISON_AFTER + HOLD_ATTEMPTS {
        assert!(!is_done(written.as_mut()).await);
        rig.ledger.tick().await;
    }
    assert!(rig.ledger.quarantined(ROOT));
    assert_eq!(stored_text(&rig), "");
    assert_only_a_flush_decides(&rig.ledger, written).await;
}

#[tokio::test]
async fn the_signal_passes_through_both_bridges_and_the_fan_out() {
    let rig = FinishedRig::new("fin-written-forwarded").await;
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let transcript = || Arc::new(TranscriptBridge::new(ledger.clone())) as Arc<dyn TurnObserver>;
    let settlement = || Arc::new(SettlementBridge::new(ledger.clone())) as Arc<dyn TurnObserver>;
    let observers: [Arc<dyn TurnObserver>; 4] = [
        transcript(),
        settlement(),
        Arc::new(FanOut(vec![transcript(), settlement()])),
        Arc::new(FanOut(vec![settlement(), transcript()])),
    ];
    let attempt = held(&rig, &ledger, "early").await;
    let mut signals: Vec<_> = observers.iter().map(|o| o.written(ROOT)).collect();
    for signal in &mut signals {
        assert!(!is_done(signal.as_mut()).await, "held");
    }
    ledger.started(&attempt.intent_key).await;
    assert_eq!(ledger.tick().await.writes.segments, 1);
    for signal in signals {
        done_in_time(signal).await;
    }
}

#[tokio::test]
async fn a_fan_out_waits_for_every_child() {
    let rig = FinishedRig::new("fin-written-children").await;
    let ledgers = [(), ()].map(|()| Arc::new(TurnLedger::manual(rig.daemon.clone())));
    let attempt = held(&rig, &ledgers[0], "one").await;
    ledgers[1].expect(ROOT, &attempt, PIN_GEN);
    let text = Output::Text("two".into());
    ledgers[1].push_output(ROOT, &attempt, text).await;
    let child =
        |n: usize| Arc::new(TranscriptBridge::new(ledgers[n].clone())) as Arc<dyn TurnObserver>;
    let fan_outs = [[0, 1], [1, 0]].map(|order| FanOut(order.map(child).into()));
    let mut signals: Vec<_> = fan_outs
        .iter()
        .map(|fan_out| fan_out.written(ROOT))
        .collect();
    for ledger in &ledgers {
        for signal in &mut signals {
            assert!(!is_done(signal.as_mut()).await, "a child still holds");
        }
        ledger.started(&attempt.intent_key).await;
        assert_eq!(ledger.tick().await.writes.segments, 1);
    }
    for signal in signals {
        done_in_time(signal).await;
    }
}
