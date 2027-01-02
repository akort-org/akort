use akort_daemon_harness::observers::UsageRecorder;
use akort_daemon_harness::settle::{
    ATTEMPT_CAP, HOLD_ATTEMPTS, POISON_AFTER, Settled, TICK, TICK_BYTES, TOTAL_CAP,
};
use akort_daemon_harness::transcript::SEGMENT_BYTES;
use akort_daemon_kernel::state::HoldReason;

use super::*;

const ATTEMPTS: usize = 64;

/// `ATTEMPTS` agents on distinct threads, each with a full 64 KiB slice and a tool call queued behind it.
async fn a64_rig(name: &str, existing_rows: usize) -> (Rig, Vec<TurnAttempt>) {
    let rig = rig(name);
    let seed = rig.started("intent-seed").await;
    rig.daemon
        .host(move |tx| {
            let template = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            for n in 0..ATTEMPTS {
                let id = format!("agent-a64-{n}");
                let mut agent = template.clone();
                agent.r#ref = Some(tx.make_ref("agents", &id, 1));
                agent.thread_id = format!("thread-a64-{n}");
                tx.put(agent);
            }
            for row in 0..existing_rows {
                let id = format!("existing-{row}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: format!("thread-a64-{}", row % ATTEMPTS),
                    turn_id: "turn-old".into(),
                    ordinal: (row / ATTEMPTS + 1) as u64,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("agents");
    let chunk = "q".repeat(TICK_BYTES);
    let mut attempts = Vec::new();
    for n in 0..ATTEMPTS {
        let agent = format!("agent-a64-{n}");
        let attempt = TurnAttempt {
            intent_key: format!("intent-a64-{n}"),
            ..seed.clone()
        };
        rig.ledger.expect(&agent, &attempt, rig.pin());
        rig.ledger.started(&attempt.intent_key).await;
        rig.text.on_text(&agent, &attempt, &chunk).await;
        rig.text
            .on_tool_call(&agent, &attempt, tool("bash", "ls"))
            .await;
        attempts.push(attempt);
    }
    (rig, attempts)
}

#[tokio::test]
async fn tick_budget_a64() {
    let (rig, _) = a64_rig("tr-a64", 0).await;
    let tick = rig.ledger.tick().await;
    assert_eq!(tick.transactions, 1);
    assert_eq!(tick.writes.segments, ATTEMPTS * TICK_BYTES / SEGMENT_BYTES);
    assert_eq!(
        tick.writes.tools, 0,
        "tool rows wait behind a spent 64 KiB budget"
    );
    assert!(
        tick.in_tx <= TICK,
        "ledger work and savepoint flushes took {:?} at A={ATTEMPTS}",
        tick.in_tx
    );
    let next = rig.ledger.tick().await;
    assert_eq!((next.writes.segments, next.writes.tools), (0, ATTEMPTS));
}

#[tokio::test]
#[ignore = "wall-clock bound for a quiet machine in release: cargo test --release -- --ignored tick_wall_clock_a64"]
async fn tick_wall_clock_a64_distinct_threads_50k_rows() {
    let (rig, _) = a64_rig("tr-a64-wall", 50_000).await;
    let started = std::time::Instant::now();
    let tick = rig.ledger.tick().await;
    let elapsed = started.elapsed();
    eprintln!(
        "A={ATTEMPTS} R=50k: in_tx {:?}, whole tick {elapsed:?}",
        tick.in_tx
    );
    assert_eq!(tick.writes.segments, ATTEMPTS * TICK_BYTES / SEGMENT_BYTES);
    assert!(
        tick.in_tx.as_millis() <= 60,
        "regression guard (median 40 ms measured + 50%): ledger work and savepoint flushes took {:?} at R=50k",
        tick.in_tx
    );
    assert!(
        elapsed <= TICK,
        "tick took {elapsed:?} at A={ATTEMPTS}, R=50k, over one tick interval"
    );
}

pub(super) fn usage_sample(
    intent: &str,
    output_tokens: u64,
) -> akort_daemon_kernel::usage::UsageSample {
    akort_daemon_kernel::usage::UsageSample {
        session: Some(akort_daemon_kernel::usage::SampleSession {
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct-usage".into(),
            session_gen: 1,
        }),
        call: Some(akort_daemon_kernel::usage::CallUsage {
            call_key: intent.into(),
            model_key: "gpt".into(),
            output_tokens,
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl Rig {
    /// Delivers an attempt carrying one usage sample and a thread watermark, as codex reports them.
    pub(super) async fn accounted(&self, intent: &str) -> TurnAttempt {
        self.daemon
            .host(|tx| {
                tx.internal()
                    .accounts
                    .entry("acct-usage".into())
                    .or_default();
                Ok(())
            })
            .await
            .expect("host")
            .expect("account");
        let attempt = self.started(intent).await;
        self.settle
            .on_attempt_usage(AGENT, &attempt, usage_sample(intent, 42))
            .await;
        self.settle
            .on_thread_watermark(AGENT, &attempt, "acct-usage", "thread-1", 42)
            .await;
        attempt
    }

    pub(super) fn usage_rows(&self) -> Vec<(String, i64)> {
        let conn = rusqlite::Connection::open_with_flags(
            self.daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open");
        let mut stmt = conn
            .prepare("SELECT event_id, call_ordinal FROM usage_calls WHERE agent_id = ?1 ORDER BY call_ordinal")
            .expect("prepare");
        stmt.query_map([AGENT], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    pub(super) fn watermark(&self) -> u64 {
        self.ledger.committed_watermark("acct-usage", "thread-1")
    }
}

#[tokio::test]
async fn usage_commits_with_the_settle_without_any_separate_write() {
    let rig = rig("tr-usage-atomic");
    let attempt = rig.accounted("intent-usage").await;
    let mut ticket = rig.finish(&attempt).await;

    rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.watermark(), 42);
    assert_eq!(
        rig.usage_rows().len(),
        1,
        "no UsageRecorder ran, yet usage landed with the watermark"
    );
    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert_eq!((reopened.watermark(), reopened.usage_rows().len()), (42, 1));
}

#[tokio::test]
async fn rolled_back_tick_leaves_neither_usage_nor_watermark() {
    let rig = rig("tr-usage-rollback");
    let attempt = rig.accounted("intent-usage").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);

    assert_eq!(rig.ledger.tick().await.faults, ["intent-usage"]);
    assert_eq!(rig.watermark(), 0);
    assert!(rig.usage_rows().is_empty());

    rig.fail_settles(false);
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!((rig.watermark(), rig.usage_rows().len()), (42, 1));
}

#[tokio::test]
async fn usage_recorder_writes_no_usage_rows() {
    let rig = rig("tr-usage-owner");
    let attempt = rig.accounted("intent-usage").await;
    let recorder = UsageRecorder::new(rig.daemon.clone());
    recorder
        .on_attempt_usage(AGENT, &attempt, usage_sample("intent-usage", 42))
        .await;

    assert!(rig.usage_rows().is_empty(), "the turn ledger owns usage");
}

/// A provider may begin a turn itself, and its result may be read again after a restart.
#[tokio::test]
async fn usage_of_a_turn_without_an_attempt_is_written_once_also_after_a_restart() {
    let rig = rig("tr-usage-own");
    let recorder = UsageRecorder::new(rig.daemon.clone());
    for key in ["own:one", "own:one", "own:two"] {
        recorder.on_usage(AGENT, usage_sample(key, 5)).await;
    }
    assert_eq!(rig.usage_rows().len(), 2);

    drop(recorder);
    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    let recorder = UsageRecorder::new(reopened.daemon.clone());
    recorder.on_usage(AGENT, usage_sample("own:two", 5)).await;
    assert_eq!(reopened.usage_rows().len(), 2, "read again");
}

#[tokio::test]
async fn an_attempt_lost_before_its_terminal_loses_its_usage_with_its_transcript() {
    let rig = rig("tr-usage-crash");
    let attempt = rig.accounted("intent-usage").await;
    rig.text.on_text(AGENT, &attempt, "in memory").await;

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert!(reopened.usage_rows().is_empty());
    assert_eq!(reopened.text(&attempt), "");
    assert_eq!(
        reopened.state(),
        (Some(v1::AgentState::Running), false),
        "the open attempt is L4b's boot recovery hold"
    );
}

impl Rig {
    /// The agent's own text for `attempt`'s turn, in ordinal order.
    pub(super) fn text_of(&self, agent: &str, attempt: &TurnAttempt) -> String {
        let mut rows: Vec<(u64, String)> = agent_transcripts(&self.daemon)
            .into_iter()
            .filter(|item| item.turn_id == attempt.turn_id)
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(t)) if t.author_id == agent => {
                    Some((item.ordinal, t.text))
                }
                _ => None,
            })
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, text)| text).collect()
    }

    async fn set_overlay(&self, on: bool) {
        self.daemon
            .host(move |tx| {
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                agent.overlay = on.then(Default::default);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("host")
            .expect("overlay");
    }
}

#[tokio::test]
async fn another_agents_flush_failure_never_holds_a_healthy_batchmate() {
    let rig = rig("tr-suspect");
    let broken = rig.started("intent-broken").await;
    rig.text.on_text(AGENT, &broken, "broken tail").await;
    let mut broken_ticket = rig.finish(&broken).await;
    let healthy = rig
        .deliver_for(ids::AGENT_QUALITY, "intent-healthy-mate")
        .await;
    rig.ledger.started("intent-healthy-mate").await;
    TranscriptBridge::new(rig.ledger.clone())
        .on_text(ids::AGENT_QUALITY, &healthy, "healthy tail")
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &healthy, TurnOutcome::Completed)
        .await;
    let mut healthy_ticket = rig.ledger.ticket("intent-healthy-mate").expect("ticket");
    rig.fail_settles(true);

    let mut finished = 0;
    for tick in 1..=20 {
        let report = rig.ledger.tick().await;
        assert!(
            report.transactions + usize::from(report.failed) <= 1,
            "tick {tick}"
        );
        finished += report.terminals.len();
        if finished == 2 {
            break;
        }
    }

    assert_eq!(
        healthy_ticket.try_settled(),
        Some(Settled::Settled),
        "cleared by settling alone"
    );
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy), "healthy tail");
    assert_eq!(broken_ticket.try_settled(), Some(Settled::Held));
    assert!(matches!(
        rig.hold().map(|h| h.reason),
        Some(HoldReason::SettleFailed { .. })
    ));
}

#[tokio::test]
async fn transient_overlay_defers_the_hold_then_holds_with_all_evidence() {
    let rig = rig("tr-hold-transient");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.set_overlay(true).await;

    for _ in 0..POISON_AFTER + 1 {
        let deferred = rig.ledger.tick().await;
        assert_eq!((deferred.transactions, deferred.failed), (1, false));
        assert!(
            deferred.terminals.is_empty(),
            "same turn and pin: retried, not dropped"
        );
    }
    assert_eq!(ticket.try_settled(), None);
    rig.set_overlay(false).await;
    rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    let Some(HoldReason::SettleFailed {
        usage,
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!(usage, vec![usage_sample("intent-poison", 42)]);
    assert_eq!((truncated_bytes, truncated_rows), TAIL);
}

#[tokio::test]
async fn superseded_poison_keeps_its_usage_drops_its_tail_and_writes_no_hold() {
    let rig = rig("tr-hold-superseded");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.struck("intent-poison").await;
    rig.daemon
        .host(|tx| {
            tx.internal()
                .agents
                .get_mut(AGENT)
                .expect("meta")
                .turn_generation = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("next turn");

    let report = rig.struck("intent-poison").await;

    assert_eq!(report.transactions, 1);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert_eq!(rig.usage_rows().len(), 1, "consumed usage is persisted");
    assert_eq!(rig.watermark(), 0, "the watermark never advances past it");
    assert!(rig.hold().is_none());
    assert_eq!(
        rig.text(&attempt),
        "",
        "the tail is discarded like a stale settle's"
    );
    assert_eq!(rig.ledger.tick().await.transactions, 0);
}

#[tokio::test]
async fn an_attempt_s_event_failure_never_rolls_back_a_batchmate() {
    let rig = rig("tr-event-scoped");
    let broken = rig.started("intent-a").await;
    rig.text.on_text(AGENT, &broken, "a tail").await;
    let mut broken_ticket = rig.finish(&broken).await;
    let healthy = rig.deliver_for(ids::AGENT_QUALITY, "intent-b").await;
    rig.ledger.started("intent-b").await;
    rig.text
        .on_text(ids::AGENT_QUALITY, &healthy, "b tail")
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &healthy, TurnOutcome::Completed)
        .await;
    let mut healthy_ticket = rig.ledger.ticket("intent-b").expect("ticket");
    rig.exec(
        "CREATE TRIGGER fail_a_event BEFORE INSERT ON event_log WHEN NEW.aggregate_kind = 'transcript' AND NEW.aggregate_id LIKE 'transcript-intent-a-%' BEGIN SELECT RAISE(ABORT, 'event'); END",
    );

    let report = rig.ledger.tick().await;

    assert_eq!((report.transactions, report.failed), (1, false));
    assert_eq!(report.faults, ["intent-a"], "A alone takes the strike");
    assert_eq!(
        report.terminals,
        [("intent-b".to_owned(), Settled::Settled)]
    );
    assert_eq!(healthy_ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy), "b tail");
    assert_eq!(broken_ticket.try_settled(), None);
    assert_eq!(rig.text(&broken), "");
}

#[tokio::test]
async fn persistent_output_failure_never_blocks_its_producer_and_holds_with_counts() {
    let rig = rig("tr-truncate");
    let attempt = rig.accounted("intent-stuck").await;
    let mut ticket = rig.ledger.ticket("intent-stuck").expect("ticket");
    rig.fail_rows_of("intent-stuck");
    let chunk = "x".repeat(TICK_BYTES);
    let chunks = 3 * ATTEMPT_CAP / TICK_BYTES;
    let (ledger, produced) = (rig.ledger.clone(), attempt.clone());
    let producer = tokio::spawn(async move {
        let text = TranscriptBridge::new(ledger.clone());
        for _ in 0..chunks {
            text.on_text(AGENT, &produced, &chunk).await;
        }
        SettlementBridge::new(ledger)
            .on_turn_settled(AGENT, &produced, TurnOutcome::Completed)
            .await;
    });

    for _ in 0..POISON_AFTER as usize + 2 {
        rig.ledger.tick().await;
        for _ in 0..chunks {
            tokio::task::yield_now().await;
        }
        if ticket.try_settled().is_some() {
            break;
        }
    }
    assert!(producer.is_finished(), "the producer was released");
    producer.await.expect("producer");
    if rig.hold().is_none() {
        rig.ledger.tick().await;
    }

    let Some(HoldReason::SettleFailed {
        usage,
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    let bytes = (chunks * TICK_BYTES) as u64;
    assert_eq!(
        (truncated_bytes, truncated_rows),
        (bytes, (bytes / SEGMENT_BYTES as u64) as u32)
    );
    assert_eq!(usage, vec![usage_sample("intent-stuck", 42)]);
    assert_eq!(rig.text(&attempt), "");
}

#[tokio::test]
async fn poisoning_and_quarantine_release_the_shared_budget() {
    const FILLERS: usize = (TOTAL_CAP - 1) / ATTEMPT_CAP;
    let rig = text_snapshot_rig("tr-budget").await;
    let filler = "f".repeat(ATTEMPT_CAP);
    for n in 0..FILLERS {
        let attempt = TurnAttempt {
            intent_key: format!("filler-{n}"),
            turn_id: "turn-filler".into(),
            turn_generation: 1,
        };
        rig.ledger.expect("agent-filler", &attempt, 1);
        rig.text.on_text("agent-filler", &attempt, &filler).await;
    }
    let left = TOTAL_CAP - FILLERS * ATTEMPT_CAP;
    let stuck = rig.started("intent-stuck").await;
    rig.text.on_text(AGENT, &stuck, &"s".repeat(left)).await;
    let mut stuck_ticket = rig.finish(&stuck).await;
    rig.fail_rows_of("intent-stuck");
    rig.hold_writes_fail(true);

    let healthy = rig.deliver_for(ids::AGENT_QUALITY, "intent-b").await;
    rig.ledger.started("intent-b").await;
    let (ledger, produced) = (rig.ledger.clone(), healthy.clone());
    let wanted = "b".repeat(TICK_BYTES);
    let producer = tokio::spawn(async move {
        TranscriptBridge::new(ledger)
            .on_text(ids::AGENT_QUALITY, &produced, &wanted)
            .await;
    });
    tokio::task::yield_now().await;
    assert!(!producer.is_finished(), "the shared budget is full");

    for _ in 0..POISON_AFTER - 1 + HOLD_ATTEMPTS {
        rig.struck("intent-stuck").await;
        tokio::task::yield_now().await;
    }
    assert!(rig.ledger.quarantined(AGENT));
    assert_eq!(stuck_ticket.try_settled(), None);
    assert!(producer.is_finished(), "the released charge admitted it");
    producer.await.expect("producer");
    rig.ledger.tick().await;
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy).len(), TICK_BYTES);
}
