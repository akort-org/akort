use akort_daemon_harness::settle::{ATTEMPT_CAP, HOLD_ATTEMPTS, POISON_AFTER, Settled, TICK_BYTES};
use akort_daemon_kernel::state::HoldReason;

use super::load::usage_sample;
use super::*;

#[tokio::test]
async fn poisoned_attempt_is_held_never_settled_and_its_tail_is_counted() {
    let rig = rig("tr-poison");
    let attempt = rig.started("intent-poison").await;
    let other = TurnAttempt {
        intent_key: "intent-bystander".into(),
        ..attempt.clone()
    };
    rig.ledger.expect(AGENT, &other, rig.pin());
    rig.ledger.started("intent-bystander").await;
    rig.text.on_text(AGENT, &other, "bystander").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);

    let first = rig.struck("intent-poison").await;
    assert!(first.terminals.is_empty());
    assert_eq!(ticket.try_settled(), None);
    assert_eq!(rig.text(&attempt), "bystander", "the batchmate committed");
    let held = rig.struck("intent-poison").await;

    assert_eq!(
        held.terminals,
        [("intent-poison".to_owned(), Settled::Held)],
        "the POISON_AFTER-th failure holds in its own tick"
    );
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    let Some(HoldReason::SettleFailed {
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!((truncated_bytes, truncated_rows), TAIL);
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "never settled"
    );
    for _ in 0..3 {
        assert_eq!(
            rig.ledger.tick().await.transactions,
            0,
            "the tail left memory with the hold"
        );
    }
    assert_eq!(
        rig.text(&attempt),
        "bystander",
        "the tail is recorded only by the hold's counts"
    );
}

#[tokio::test]
async fn ticket_is_never_held_before_the_hold_commits() {
    let rig = text_snapshot_rig("tr-poison-ticket").await;
    let attempt = rig.started("intent-poison").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.struck("intent-poison").await;
    rig.commit_after_hold_fails(true);

    let failed = rig.ledger.tick().await;
    assert_eq!((failed.transactions, failed.failed), (1, true));
    assert_eq!(
        ticket.try_settled(),
        None,
        "a rolled-back hold resolves nothing"
    );
    assert!(rig.hold().is_none());

    rig.commit_after_hold_fails(false);
    let held = rig.struck("intent-poison").await;
    assert_eq!(
        held.terminals.len(),
        1,
        "the whole-tx rollback struck nothing"
    );
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    assert!(rig.hold().is_some());
}

#[tokio::test]
async fn poison_hold_fenced_when_ownership_moves_on() {
    let rig = rig("tr-poison-fence");
    let attempt = rig.started("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.struck("intent-poison").await;

    rig.daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
            meta.turn_generation = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("next turn");
    let report = rig.struck("intent-poison").await;

    assert_eq!(report.transactions, 1);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert!(rig.hold().is_none(), "no hold lands on the newer turn");
}

#[tokio::test]
async fn poison_settle_durable_hold_survives_reopen() {
    let rig = rig("tr-poison-reopen");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let pin = rig.pin();
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-poison").await;
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    rig.fail_settles(false);

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let hold = daemon
        .read(|s| s.internal.agents[AGENT].hold.clone())
        .expect("durable hold");
    let HoldReason::SettleFailed {
        attempt: held,
        usage,
        truncated_bytes,
        truncated_rows,
    } = hold.reason
    else {
        panic!("settle-failed hold, got {hold:?}");
    };
    assert_eq!(
        (
            held.intent_key.as_str(),
            held.turn_id.as_str(),
            held.turn_generation,
            held.pin_generation
        ),
        ("intent-poison", attempt.turn_id.as_str(), 1, pin)
    );
    assert_eq!(
        usage,
        vec![usage_sample("intent-poison", 42)],
        "the unwritten usage is durable"
    );
    assert_eq!(
        (truncated_bytes, truncated_rows),
        TAIL,
        "the unwritten tail is counted, never silently lost"
    );
}

#[tokio::test]
async fn held_usage_never_advances_the_watermark() {
    let rig = rig("tr-poison-usage");
    let attempt = rig.accounted("intent-poison").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_usage_of(AGENT);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-poison").await;
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Held));

    let Some(HoldReason::SettleFailed { usage, .. }) = rig.hold().map(|h| h.reason) else {
        panic!("settle-failed hold");
    };
    assert_eq!(usage, vec![usage_sample("intent-poison", 42)]);
    assert!(rig.usage_rows().is_empty());
    rig.settle
        .on_thread_watermark(AGENT, &attempt, "acct-usage", "thread-1", 42)
        .await;
    rig.ledger.tick().await;
    assert!(
        rig.watermark() < 42,
        "a late codex update cannot count the held usage"
    );
}

#[tokio::test]
async fn quarantined_attempt_leaves_the_turn_open() {
    let rig = text_snapshot_rig("tr-quarantine-open").await;
    let attempt = rig.started("intent-quarantine").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.hold_writes_fail(true);
    for _ in 0..POISON_AFTER - 1 + HOLD_ATTEMPTS {
        rig.struck("intent-quarantine").await;
    }
    rig.hold_writes_fail(false);

    assert!(rig.ledger.quarantined(AGENT));
    assert!(!rig.ledger.quarantined(ids::AGENT_QUALITY));
    assert_eq!(rig.ledger.tick().await.transactions, 0, "never retried");
    assert_eq!(ticket.try_settled(), None);
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "open in the DB"
    );
    assert!(rig.hold().is_none());
}

const POISONED: [&str; 3] = [
    ids::AGENT_QUALITY,
    ids::AGENT_OFFLINE_SUITE,
    ids::AGENT_MAP_VIEW,
];

impl Rig {
    /// One attempt per agent in `POISONED`; the first two fail their usage insert, the last its settle after a > 64 KiB tail.
    async fn independent_poisons(&self, tail: &str) -> Vec<SettleTicket> {
        let mut tickets = Vec::new();
        for agent in POISONED {
            let intent = format!("intent-{agent}");
            let poisoned = self.deliver_for(agent, &intent).await;
            self.ledger.started(&intent).await;
            self.settle
                .on_attempt_usage(agent, &poisoned, usage_sample(&intent, 7))
                .await;
            if agent == AGENT {
                self.text.on_text(agent, &poisoned, tail).await;
                self.fail_settles_of(agent, true);
            } else {
                self.fail_usage_of(agent);
            }
            self.settle
                .on_turn_settled(agent, &poisoned, TurnOutcome::Completed)
                .await;
            tickets.push(self.ledger.ticket(&intent).expect("ticket"));
        }
        tickets
    }

    fn assert_holds(&self) {
        for agent in POISONED {
            let hold = self
                .daemon
                .read(|s| s.internal.agents[agent].hold.clone())
                .expect("durable hold");
            let HoldReason::SettleFailed { attempt, .. } = hold.reason else {
                panic!("settle-failed hold");
            };
            assert_eq!(
                attempt.intent_key,
                format!("intent-{agent}"),
                "each hold carries its own fence"
            );
        }
    }
}

#[tokio::test]
async fn own_savepoint_failures_never_delay_a_healthy_full_drain_one_tx_per_tick() {
    let rig = rig("tr-mixed");
    let tail = "p".repeat(TICK_BYTES + 36 * 1024);
    let tickets = rig.independent_poisons(&tail).await;
    let healthy = rig
        .deliver_for(ids::AGENT_COORDINATOR, "intent-healthy")
        .await;
    rig.ledger.started("intent-healthy").await;
    let full = "h".repeat(ATTEMPT_CAP);
    TranscriptBridge::new(rig.ledger.clone())
        .on_text(ids::AGENT_COORDINATOR, &healthy, &full)
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_COORDINATOR, &healthy, TurnOutcome::Completed)
        .await;
    let mut ticket = rig.ledger.ticket("intent-healthy").expect("healthy ticket");

    let mut settled_on = std::collections::HashMap::new();
    for tick in 1..=DRAIN_TICKS {
        let report = rig.ledger.tick().await;
        assert!(
            report.transactions <= 1 && !report.failed,
            "tick {tick}: {report:?}"
        );
        for (key, _) in report.terminals {
            settled_on.insert(key, tick);
        }
        if settled_on.len() == POISONED.len() + 1 {
            break;
        }
    }

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    let healthy_tick = settled_on["intent-healthy"];
    assert!(
        healthy_tick <= DRAIN_TICKS,
        "healthy drain took {healthy_tick}"
    );
    assert_eq!(
        rig.text_of(ids::AGENT_COORDINATOR, &healthy),
        full,
        "the full tail landed"
    );
    let n = POISON_AFTER as usize;
    for agent in &POISONED[..2] {
        assert_eq!(settled_on[&format!("intent-{agent}")], n, "{agent}");
    }
    assert_eq!(
        settled_on[&format!("intent-{AGENT}")],
        n + 1,
        "the first 64 KiB committed, then N own failures"
    );
    for mut ticket in tickets {
        assert_eq!(ticket.try_settled(), Some(Settled::Held));
    }
    rig.assert_holds();
    let Some(HoldReason::SettleFailed {
        truncated_bytes, ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!(
        truncated_bytes as usize,
        tail.len() - TICK_BYTES,
        "only the rolled-back slice is unwritten"
    );
}

#[tokio::test]
async fn poisons_are_held_within_the_bound_under_sustained_healthy_load() {
    let rig = rig("tr-starve");
    let tickets = rig.independent_poisons("short tail").await;
    let healthy = rig
        .deliver_for(ids::AGENT_COORDINATOR, "intent-stream")
        .await;
    rig.ledger.started("intent-stream").await;
    let chunk = "s".repeat(TICK_BYTES);
    let producer = TranscriptBridge::new(rig.ledger.clone());

    let mut held = Vec::new();
    for tick in 1..=POISON_AFTER as usize + 1 {
        producer
            .on_text(ids::AGENT_COORDINATOR, &healthy, &chunk)
            .await;
        let report = rig.ledger.tick().await;
        assert_eq!((report.transactions, report.failed), (1, false));
        assert!(report.writes.segments > 0, "healthy output every tick");
        held.extend(
            report
                .terminals
                .iter()
                .filter(|(_, settled)| *settled == Settled::Held)
                .map(|_| tick),
        );
    }

    assert_eq!(held, [POISON_AFTER as usize; 3]);
    for mut ticket in tickets {
        assert_eq!(ticket.try_settled(), Some(Settled::Held));
    }
    rig.assert_holds();
}

#[tokio::test]
async fn failing_hold_is_quarantined_and_never_blocks_the_queue() {
    let rig = text_snapshot_rig("tr-quarantine").await;
    let attempt = rig.started("intent-quarantine").await;
    let quarantined = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.struck("intent-quarantine").await;
    rig.hold_writes_fail(true);
    for _ in 0..HOLD_ATTEMPTS {
        rig.struck("intent-quarantine").await;
    }
    let idle = rig.ledger.tick().await;
    assert_eq!(
        (idle.transactions, idle.failed),
        (0, false),
        "quarantined: never retried"
    );
    rig.hold_writes_fail(false);

    let other = rig.deliver_for(ids::AGENT_QUALITY, "intent-next").await;
    rig.ledger.started("intent-next").await;
    rig.settle
        .on_attempt_usage(ids::AGENT_QUALITY, &other, usage_sample("intent-next", 1))
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &other, TurnOutcome::Completed)
        .await;
    let mut next = rig.ledger.ticket("intent-next").expect("ticket");
    rig.fail_usage_of(ids::AGENT_QUALITY);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-next").await;
    }
    assert_eq!(
        next.try_settled(),
        Some(Settled::Held),
        "the quarantined attempt blocks nothing"
    );
    assert!(
        rig.hold().is_none(),
        "the quarantined turn stays open without a hold"
    );
    drop(quarantined);
}

#[tokio::test]
async fn backpressure_reserves_before_enqueue_and_drops_nothing() {
    let rig = rig("tr-backpressure");
    let attempt = rig.started("intent-bp").await;
    let delta = "é".repeat(ATTEMPT_CAP);
    let (ledger, producer_attempt, producer_delta) =
        (rig.ledger.clone(), attempt.clone(), delta.clone());
    let producer = tokio::spawn(async move {
        TranscriptBridge::new(ledger)
            .on_text(AGENT, &producer_attempt, &producer_delta)
            .await;
    });
    tokio::task::yield_now().await;
    assert!(
        !producer.is_finished(),
        "a delta over the cap is admitted only up to it"
    );

    let mut ticks = 0;
    while !producer.is_finished() {
        rig.ledger.tick().await;
        tokio::task::yield_now().await;
        ticks += 1;
        assert!(ticks <= 64);
    }
    producer.await.expect("producer");
    let mut ticket = rig.finish(&attempt).await;
    let drain = ticks_to_settle(&rig).await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert!(drain <= DRAIN_TICKS);
    assert_eq!(rig.text(&attempt), delta);
}
