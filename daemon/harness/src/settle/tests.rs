//! Unit tests for settle slicing, hold planning, truncation, and durable flushing.

use super::*;
use crate::Io;
use crate::mcp::advisories::CommandSample;
use crate::pool::TurnObserver;

fn entry(pending: Vec<Output>, terminal: bool) -> Entry {
    Entry {
        agent_id: "a1".into(),
        attempt: TurnAttempt {
            intent_key: "i1".into(),
            turn_id: "t1".into(),
            turn_generation: 1,
        },
        pin_generation: 1,
        started: true,
        pending_cost: pending.iter().map(cost).sum(),
        pending: pending.into(),
        cursor: Cursor::default(),
        usage: Vec::new(),
        watermark: None,
        signal: None,
        terminal: terminal.then_some(TurnOutcome::Completed),
        just_ended: false,
        tickets: Vec::new(),
        strikes: 0,
        phase: Phase::Normal,
        hold_failures: 0,
        truncated: None,
        model_verified: false,
        replayed: String::new(),
    }
}

fn tool() -> Output {
    call("call-1")
}

fn call(id: &str) -> Output {
    Output::Tool {
        call_id: id.into(),
        key: "bash".into(),
        summary: "ls".into(),
    }
}

#[test]
fn back_text_is_consumed_by_length_so_coalesced_appends_survive() {
    let batch = slice(&entry(vec![tool(), Output::Text("abc".into())], true));
    assert_eq!((batch.whole, batch.partial), (1, 3));
    assert!(batch.terminal.is_some(), "the whole buffer drains");
}

#[test]
fn slice_caps_text_at_tick_bytes_and_withholds_the_terminal() {
    let text = "é".repeat(TICK_BYTES);
    let batch = slice(&entry(vec![Output::Text(text), tool()], true));
    assert_eq!((batch.whole, batch.partial), (0, TICK_BYTES));
    assert!(batch.terminal.is_none());
}

#[test]
fn a_tool_row_never_overruns_the_remaining_budget() {
    let text = "x".repeat(TICK_BYTES - TOOL_COST + 1);
    let batch = slice(&entry(vec![Output::Text(text), tool()], false));
    assert_eq!((batch.whole, batch.rows.len()), (1, 1));
}

#[test]
fn tool_rows_per_tick_are_capped() {
    let batch = slice(&entry(vec![tool(); 3 * TICK_TOOLS], true));
    assert_eq!(batch.whole, TICK_TOOLS);
    assert!(batch.terminal.is_none());
}

#[test]
fn a_full_buffer_drains_within_the_bound() {
    let worst = (TICK_BYTES - MAX_UNIT_COST + 1) * DRAIN_TICKS;
    assert!(ATTEMPT_CAP < worst);
}

#[test]
fn the_hold_is_planned_only_when_one_more_failure_poisons_a_terminal() {
    let mut struck = entry(vec![Output::Text("tail".into()), tool()], true);
    struck.strikes = POISON_AFTER - 2;
    assert!(plan("i1", &struck, None).is_some_and(|p| p.hold.is_none()));
    struck.strikes = POISON_AFTER - 1;
    let poisons = plan("i1", &struck, None).expect("planned");
    assert!(poisons.slice.is_some());
    assert_eq!(
        poisons.hold.map(|h| (h.truncated.bytes, h.truncated.rows)),
        Some((4 + 4 + 2, 2))
    );
    struck.terminal = None;
    assert!(
        plan("i1", &struck, None).is_some_and(|p| p.hold.is_none()),
        "no hold before the terminal"
    );
}

#[test]
fn a_poisoned_attempt_plans_only_its_hold_and_a_quarantined_one_nothing() {
    let mut poisoned = entry(Vec::new(), true);
    poisoned.phase = Phase::Poisoned;
    assert!(plan("i1", &poisoned, None).is_some_and(|p| p.slice.is_none() && p.hold.is_some()));
    poisoned.phase = Phase::Quarantined;
    assert!(plan("i1", &poisoned, None).is_none());
}

#[test]
fn held_rows_are_counted_with_the_utf8_packer() {
    let mut tally = Tally::default();
    tally.add(&Output::Text("é".repeat(SEGMENT_BYTES / 2 + 1)));
    assert_eq!(
        (tally.bytes, tally.rows),
        (SEGMENT_BYTES as u64 + 2, 2),
        "a 2-byte char never straddles a segment"
    );
    let mut open = entry(Vec::new(), true);
    open.cursor.open = Some(super::super::transcript::OpenSegment {
        item_id: "t".into(),
        ordinal: 1,
        len: SEGMENT_BYTES - 3,
    });
    let mut tally = Tally::after(&open.cursor);
    tally.add(&Output::Text("abc".into()));
    tally.add(&Output::Text("d".into()));
    assert_eq!(
        (tally.bytes, tally.rows),
        (4, 1),
        "fills the open segment first"
    );
}

#[test]
fn truncation_releases_the_charge_and_keeps_counting() {
    let mut struck = entry(vec![Output::Text("x".repeat(100)), tool()], false);
    assert_eq!(truncate(&mut struck), 100 + TOOL_COST);
    assert!(struck.pending.is_empty());
    assert_eq!(
        struck.truncated.map(|t| (t.bytes, t.rows)),
        Some((100 + 4 + 2, 2))
    );
}

mod finished;
mod strict;
mod tool_results;

#[tokio::test]
async fn reattached_attempt_seeds_transcript_cursor_past_existing_rows() {
    use crate::daemon::test_support::{self as ts, TempDir};

    let dir = TempDir::new("settle-reattach-cursor");
    let daemon = crate::daemon::AkortDaemon::open(
        crate::daemon::DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()),
    )
    .expect("open daemon");
    daemon
        .host(|tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                title: "worker".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let attempt = TurnAttempt {
        intent_key: "intent-reattach".into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
    };
    let ledger1 = TurnLedger::manual(daemon.clone());
    ledger1.expect("a1", &attempt, 1);
    ledger1.started(&attempt.intent_key).await;
    ledger1
        .push_output("a1", &attempt, Output::Text("before-restart ".into()))
        .await;
    ledger1.push_output("a1", &attempt, tool()).await;
    assert!(ledger1.flush_durably().await);

    let rows_by_id = || -> BTreeMap<String, v1::TranscriptItem> {
        let rows = daemon.transcript_rows("thread-a1").expect("rows");
        rows.into_iter()
            .map(|row| (crate::state::ref_id(&row.r#ref), row))
            .collect()
    };
    let before_ids: Vec<String> = rows_by_id().into_keys().collect();
    assert_eq!(
        before_ids,
        vec![
            "transcript-intent-reattach-1",
            "transcript-intent-reattach-2"
        ]
    );

    // Simulate daemon restart: fresh in-memory TurnLedger re-registers the open attempt.
    let ledger2 = TurnLedger::manual(daemon.clone());
    ledger2.expect("a1", &attempt, 1);
    ledger2.started(&attempt.intent_key).await;
    ledger2
        .push_output("a1", &attempt, Output::Text("after-restart".into()))
        .await;
    ledger2.push_output("a1", &attempt, call("call-2")).await;
    assert!(ledger2.flush_durably().await);

    let rows = rows_by_id();
    assert_eq!(
        rows.len(),
        4,
        "post-restart output must append, never overwrite"
    );
    assert_eq!(
        rows["transcript-intent-reattach-1"].body,
        Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "a1".into(),
            text: "before-restart ".into(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            author_label: Some("worker".into()),
        }))
    );
    assert!(matches!(
        rows["transcript-intent-reattach-2"].body,
        Some(v1::transcript_item::Body::Tool(_))
    ));
    assert_eq!(
        rows["transcript-intent-reattach-3"].body,
        Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "a1".into(),
            text: "after-restart".into(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            author_label: Some("worker".into()),
        }))
    );
    assert!(matches!(
        rows["transcript-intent-reattach-4"].body,
        Some(v1::transcript_item::Body::Tool(_))
    ));
    daemon.shutdown();
}

#[tokio::test]
async fn fanout_flush_durably_forwards_to_inner_observers() {
    use crate::daemon::test_support::{self as ts, TempDir};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingObserver(Arc<AtomicUsize>);

    impl TurnObserver for CountingObserver {
        fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(
            &'a self,
            _agent_id: &'a str,
            _path: &'a str,
            _changed_loc: u64,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn flush_durably<'a>(&'a self, _agent_id: &'a str) -> Io<'a, bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        }
    }

    let dir = TempDir::new("settle-fanout-flush");
    let daemon = crate::daemon::AkortDaemon::open(
        crate::daemon::DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()),
    )
    .expect("open daemon");
    daemon
        .host(|tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                title: "worker".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    let attempt = TurnAttempt {
        intent_key: "intent-flush".into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
    };
    let unstarted = TurnAttempt {
        intent_key: "intent-unstarted".into(),
        turn_id: "turn-2".into(),
        turn_generation: 1,
    };
    ledger.expect("a1", &attempt, 1);
    ledger.started(&attempt.intent_key).await;
    // Larger than TICK_BYTES so flush_durably must loop across multiple chunks.
    let big = "a".repeat(TICK_BYTES + 1024);
    ledger
        .push_output("a1", &attempt, Output::Text(big.clone()))
        .await;
    // Another agent's unstarted entry must not stop or spin this agent's flush.
    ledger.expect("a2", &unstarted, 1);
    ledger
        .push_output("a2", &unstarted, Output::Text("held".into()))
        .await;

    let count1 = Arc::new(AtomicUsize::new(0));
    let count2 = Arc::new(AtomicUsize::new(0));
    let fanout = FanOut(vec![
        Arc::new(CountingObserver(count1.clone())),
        Arc::new(SettlementBridge::new(ledger.clone())),
        Arc::new(CountingObserver(count2.clone())),
    ]);
    assert!(fanout.flush_durably("a1").await);

    assert_eq!(count1.load(Ordering::SeqCst), 1);
    assert_eq!(count2.load(Ordering::SeqCst), 1);
    let rows = daemon.transcript_rows("thread-a1").expect("rows");
    let persisted: String = rows
        .iter()
        .filter(|item| item.turn_id == "turn-1")
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(persisted.len(), big.len());
    daemon.shutdown();
}

#[tokio::test]
async fn flush_durably_returns_true_on_clean_drain_and_false_on_writer_stopped() {
    use crate::daemon::DaemonConfig;
    use crate::daemon::test_support::{self as ts, TempDir};
    use crate::fixture::ids;

    const AGENT: &str = ids::AGENT_MAP_VIEW;
    let dir = TempDir::new("settle-flush-writer-stopped");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(ts::clock())
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
            meta.turn_id = "turn-flush-1".to_owned();
            meta.turn_generation = 1;
            meta.turn_settled = false;
            let mut row = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            row.state = Some(v1::AgentState::Running as i32);
            tx.put(row);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
    let ledger = TurnLedger::manual(daemon.clone());

    let attempt1 = TurnAttempt {
        intent_key: "intent-flush-ok".into(),
        turn_id: "turn-flush-1".into(),
        turn_generation: 1,
    };
    let unstarted = TurnAttempt {
        intent_key: "intent-flush-unstarted".into(),
        turn_id: "turn-flush-unstarted".into(),
        turn_generation: 1,
    };
    ledger.expect(AGENT, &attempt1, pin);
    ledger.started(&attempt1.intent_key).await;
    ledger
        .push_output(AGENT, &attempt1, Output::Text("persisted".into()))
        .await;
    ledger.settled(AGENT, &attempt1, TurnOutcome::Completed);
    ledger.expect(AGENT, &unstarted, pin);
    ledger
        .push_output(AGENT, &unstarted, Output::Text("still-unstarted".into()))
        .await;

    assert!(
        ledger.flush_durably().await,
        "clean drain with an unstarted entry must return true"
    );
    assert!(!ledger.tracks(&attempt1.intent_key));
    assert!(ledger.tracks(&unstarted.intent_key));

    let attempt2 = TurnAttempt {
        intent_key: "intent-flush-stopped".into(),
        turn_id: "turn-flush-2".into(),
        turn_generation: 2,
    };
    ledger.expect(AGENT, &attempt2, pin);
    ledger.started(&attempt2.intent_key).await;
    ledger
        .push_output(AGENT, &attempt2, Output::Text("unpersisted".into()))
        .await;

    daemon.shutdown();
    assert!(
        !ledger.flush_durably().await,
        "WriterStopped with pending output must return false"
    );
    assert!(ledger.tracks(&attempt2.intent_key));

    ledger.settled(AGENT, &attempt2, TurnOutcome::Completed);
    assert!(
        !ledger.flush_durably().await,
        "WriterStopped with pending terminal must return false"
    );
    assert!(ledger.tracks(&attempt2.intent_key));
}

#[tokio::test]
async fn flush_durably_returns_false_on_attempt_savepoint_fault() {
    use crate::daemon::DaemonConfig;
    use crate::daemon::test_support::{self as ts, TempDir};
    use crate::fixture::ids;

    const AGENT: &str = ids::AGENT_MAP_VIEW;
    let dir = TempDir::new("settle-flush-savepoint-fault");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(ts::clock())
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
            meta.turn_id = "turn-fault".to_owned();
            meta.turn_generation = 1;
            meta.turn_settled = false;
            let mut row = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            row.state = Some(v1::AgentState::Running as i32);
            tx.put(row);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
    let ledger = TurnLedger::manual(daemon.clone());
    ledger.set_outage_terminal(Arc::new(|_, _| {
        Err(crate::error::issue(v1::IssueCode::Unsupported))
    }));

    let attempt = TurnAttempt {
        intent_key: "intent-savepoint-fault".into(),
        turn_id: "turn-fault".into(),
        turn_generation: 1,
    };
    ledger.expect(AGENT, &attempt, pin);
    ledger.started(&attempt.intent_key).await;
    ledger
        .push_output(AGENT, &attempt, Output::Text("faulted".into()))
        .await;
    ledger.record_provider_signal(
        AGENT,
        &attempt,
        ProviderSignal {
            network_failure: true,
            ..Default::default()
        },
    );
    ledger.settled(AGENT, &attempt, TurnOutcome::Completed);

    assert!(
        !ledger.flush_durably().await,
        "per-attempt savepoint failure must return false"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn fanout_flush_durably_returns_false_if_any_observer_fails_and_flushes_all() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixedObserver {
        count: Arc<AtomicUsize>,
        result: bool,
    }

    impl TurnObserver for FixedObserver {
        fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(
            &'a self,
            _agent_id: &'a str,
            _path: &'a str,
            _changed_loc: u64,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn flush_durably<'a>(&'a self, _agent_id: &'a str) -> Io<'a, bool> {
            self.count.fetch_add(1, Ordering::SeqCst);
            let result = self.result;
            Box::pin(async move { result })
        }
    }

    let c1 = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::new(AtomicUsize::new(0));
    let c3 = Arc::new(AtomicUsize::new(0));
    let fanout = FanOut(vec![
        Arc::new(FixedObserver {
            count: c1.clone(),
            result: true,
        }),
        Arc::new(FixedObserver {
            count: c2.clone(),
            result: false,
        }),
        Arc::new(FixedObserver {
            count: c3.clone(),
            result: true,
        }),
    ]);

    assert!(
        !fanout.flush_durably("a1").await,
        "FanOut must return false when any inner observer fails"
    );
    assert_eq!(c1.load(Ordering::SeqCst), 1);
    assert_eq!(c2.load(Ordering::SeqCst), 1);
    assert_eq!(
        c3.load(Ordering::SeqCst),
        1,
        "FanOut must still flush observers after a failing one"
    );
}
