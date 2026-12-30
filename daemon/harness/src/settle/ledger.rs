//! In-memory ledger of delivered turn attempts awaiting buffered writes and settlement.

use std::collections::VecDeque;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::{
    ATTEMPT_CAP, AkortDaemon, Cursor, DispatchedGovernance, Entry, Inner, Ledger, OutageTerminal,
    Output, Phase, ProviderSignal, SettleTicket, Settled, TICK, TOOL_COST, TOTAL_CAP, Tally,
    TickReport, TurnAttempt, TurnOutcome, UsageSample, Watermark, cost, governance,
    is_strict_governance, matching,
};
use crate::state::AccountEndpoint;

/// Attempts the runner delivered, keyed by `intent_key`; in memory, so turns in flight across a restart are not settled here.
pub struct TurnLedger {
    inner: Arc<Inner>,
    flusher: Option<tokio::task::AbortHandle>,
}

impl Drop for TurnLedger {
    fn drop(&mut self) {
        if let Some(flusher) = &self.flusher {
            flusher.abort();
        }
    }
}

impl TurnLedger {
    /// A ledger flushed every [`TICK`] by its own task on the current runtime.
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        let mut ledger = Self::manual(daemon);
        let weak = Arc::downgrade(&ledger.inner);
        ledger.flusher = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => Some(runtime.spawn(flush_every_tick(weak)).abort_handle()),
            Err(_) => {
                tracing::error!("turn ledger created outside a runtime; nothing flushes it");
                None
            }
        };
        ledger
    }

    /// A ledger flushed only by [`Self::tick`].
    pub fn manual(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            inner: Arc::new(Inner {
                daemon,
                entries: Mutex::new(Ledger::default()),
                space: Notify::new(),
                tick: tokio::sync::Mutex::new(()),
                outage: Mutex::new(None),
            }),
            flusher: None,
        }
    }

    /// The outage close L7a installs; without it a recorded signal settles normally.
    pub fn set_outage_terminal(&self, hook: OutageTerminal) {
        *self.inner.outage.lock() = Some(hook);
    }

    /// Recorded before `deliver_turn`, with the pin generation the claim was authorized at.
    pub fn expect(&self, agent_id: &str, attempt: &TurnAttempt, pin_generation: u64) {
        let mut ledger = self.inner.entries.lock();
        ledger.remove(&attempt.intent_key);
        ledger.entries.insert(
            attempt.intent_key.clone(),
            Entry {
                agent_id: agent_id.to_owned(),
                attempt: attempt.clone(),
                pin_generation,
                started: false,
                pending: VecDeque::new(),
                pending_cost: 0,
                // The first slice recounts the rows this intent already persisted, inside its own tx.
                cursor: Cursor::default(),
                usage: Vec::new(),
                watermark: None,
                signal: None,
                terminal: None,
                tickets: Vec::new(),
                strikes: 0,
                phase: Phase::Normal,
                hold_failures: 0,
                truncated: None,
                model_verified: false,
            },
        );
    }

    /// The dispatch ended without the runtime owning the turn; its buffers and any held terminal event are dropped unwritten.
    pub fn forget(&self, intent_key: &str) {
        let mut ledger = self.inner.entries.lock();
        ledger.governance.remove(intent_key);
        if ledger.remove(intent_key).is_some() {
            drop(ledger);
            self.inner.space.notify_waiters();
        }
    }

    /// Retains the admitted dispatch facts so the settle verifies the executed model against the dispatched policy.
    pub(crate) fn record_dispatched_governance(&self, intent_key: &str, gov: DispatchedGovernance) {
        self.inner
            .entries
            .lock()
            .governance
            .insert(intent_key.to_owned(), gov);
    }

    pub(crate) fn dispatched_governance(&self, intent_key: &str) -> Option<DispatchedGovernance> {
        self.inner
            .entries
            .lock()
            .governance
            .get(intent_key)
            .cloned()
    }

    /// Whether the dispatch gate admitted `intent_key` to exactly `endpoint`; false for a turn it never admitted.
    pub(crate) fn admitted_to(&self, intent_key: &str, endpoint: Option<&AccountEndpoint>) -> bool {
        self.dispatched_governance(intent_key).is_some_and(|gov| {
            gov.endpoint_fingerprint == endpoint.map(governance::endpoint_fingerprint)
        })
    }

    pub(crate) fn forget_governance(&self, intent_key: &str) {
        self.inner.entries.lock().governance.remove(intent_key);
    }

    /// True while `intent_key` has a delivered attempt in the ledger.
    pub(crate) fn tracks(&self, intent_key: &str) -> bool {
        self.inner.entries.lock().entries.contains_key(intent_key)
    }

    /// The outbox committed the dispatch; buffered output and a held terminal event flush from the next tick. Never waits.
    pub async fn started(&self, intent_key: &str) {
        if let Some(entry) = self.inner.entries.lock().entries.get_mut(intent_key) {
            entry.started = true;
        }
    }

    /// Resolves once the attempt's terminal event is applied by a committed tick; `None` for an attempt not in the ledger.
    pub fn ticket(&self, intent_key: &str) -> Option<SettleTicket> {
        let mut ledger = self.inner.entries.lock();
        let entry = ledger.entries.get_mut(intent_key)?;
        let (done, wait) = oneshot::channel();
        entry.tickets.push(done);
        Some(SettleTicket(wait))
    }

    /// Buffers `attempt`'s output, reserving its cost first; text is admitted in UTF-8-whole pieces as room frees. Never drops.
    pub async fn push_output(&self, agent_id: &str, attempt: &TurnAttempt, output: Output) {
        let mut rest = Some(output);
        while let Some(output) = rest.take() {
            let space = self.inner.space.notified();
            tokio::pin!(space);
            space.as_mut().enable();
            {
                let mut ledger = self.inner.entries.lock();
                let total = ledger.total;
                let strict = ledger
                    .governance
                    .get(&attempt.intent_key)
                    .is_some_and(is_strict_governance);
                let Some(entry) = matching(&mut ledger, agent_id, attempt) else {
                    tracing::debug!(
                        agent_id,
                        ?attempt,
                        "output for an attempt this daemon did not deliver; ignored"
                    );
                    return;
                };
                if entry.terminal.is_some() {
                    tracing::warn!(
                        agent_id,
                        ?attempt,
                        "output after the terminal event; ignored"
                    );
                    return;
                }
                if let Some(truncated) = entry.truncated.as_mut() {
                    truncated.add(&output);
                    return;
                }
                let room = (ATTEMPT_CAP - entry.pending_cost).min(TOTAL_CAP.saturating_sub(total));
                let (admitted, left) = match output {
                    Output::Text(mut text) => {
                        let take = text.floor_char_boundary(room);
                        let tail = text.split_off(take);
                        (
                            (take > 0).then_some(Output::Text(text)),
                            (!tail.is_empty()).then_some(Output::Text(tail)),
                        )
                    }
                    tool if room >= TOOL_COST => (Some(tool), None),
                    tool => (None, Some(tool)),
                };
                if let Some(admitted) = admitted {
                    let charged = cost(&admitted);
                    entry.pending_cost += charged;
                    match (entry.pending.back_mut(), admitted) {
                        (Some(Output::Text(back)), Output::Text(delta)) => back.push_str(&delta),
                        (_, admitted) => entry.pending.push_back(admitted),
                    }
                    ledger.total += charged;
                }
                rest = left;
                // A held strict turn cannot drain before its terminal, so waiting for room would deadlock it.
                if strict
                    && let Some(overflow) = rest.take()
                    && let Some(entry) = matching(&mut ledger, agent_id, attempt)
                {
                    entry
                        .truncated
                        .get_or_insert_with(|| Tally::after(&entry.cursor))
                        .add(&overflow);
                }
            }
            if rest.is_some() {
                space.await;
            }
        }
    }

    /// Keeps the attempt's own usage samples for the settle; a sample of any other attempt is dropped.
    pub fn record_usage(&self, agent_id: &str, attempt: &TurnAttempt, sample: UsageSample) {
        if let Some(entry) = matching(&mut self.inner.entries.lock(), agent_id, attempt) {
            entry.usage.push(sample);
        }
    }

    /// Keeps the thread total counted through the attempt; it commits in the tick that settles the attempt.
    pub fn record_watermark(&self, agent_id: &str, attempt: &TurnAttempt, watermark: Watermark) {
        if let Some(entry) = matching(&mut self.inner.entries.lock(), agent_id, attempt) {
            entry.watermark = Some(watermark);
        }
    }

    /// The total committed for `thread_id` under `account_key`; in-flight attempts are not part of it.
    pub fn committed_watermark(&self, account_key: &str, thread_id: &str) -> u64 {
        self.inner.daemon.read(|state| {
            state
                .internal
                .accounts
                .get(account_key)
                .and_then(|account| account.codex_thread_totals.get(thread_id))
                .copied()
                .unwrap_or(0)
        })
    }

    /// HealthBridge's slot: the signal routes this attempt's terminal through the outage close.
    pub fn record_provider_signal(
        &self,
        agent_id: &str,
        attempt: &TurnAttempt,
        signal: ProviderSignal,
    ) {
        if let Some(entry) = matching(&mut self.inner.entries.lock(), agent_id, attempt) {
            entry.signal = Some(signal);
        }
    }

    /// Enqueues the terminal event and returns; a tick applies it once the attempt started and drained ([`Self::ticket`] awaits that).
    pub fn settled(&self, agent_id: &str, attempt: &TurnAttempt, outcome: TurnOutcome) {
        let mut ledger = self.inner.entries.lock();
        let Some(entry) = matching(&mut ledger, agent_id, attempt) else {
            tracing::warn!(
                agent_id,
                ?attempt,
                "terminal event for an attempt this daemon did not deliver; ignored"
            );
            return;
        };
        match &outcome {
            TurnOutcome::Failed(reason) => {
                tracing::warn!(agent_id, ?attempt, %reason, "turn failed in the runtime");
            }
            TurnOutcome::NotRun(reason) => {
                tracing::warn!(agent_id, ?attempt, %reason, "the runtime never started");
            }
            TurnOutcome::Completed | TurnOutcome::Cancelled => {}
        }
        entry.terminal = Some(outcome);
    }

    /// One flush, one host tx: every ready attempt in its own savepoint.
    pub async fn tick(&self) -> TickReport {
        self.inner.tick().await
    }

    /// Drains ready buffered output and terminals across `TICK_BYTES` chunks; returns `false` if any write failed or stalled.
    pub async fn flush_durably(&self) -> bool {
        let mut all_flushed = true;
        loop {
            let before = {
                let ledger = self.inner.entries.lock();
                (ledger.total, ledger.entries.len())
            };
            let report = self.tick().await;
            if report.failed {
                return false;
            }
            if !report.faults.is_empty() {
                all_flushed = false;
            }
            if report.transactions == 0 {
                return all_flushed;
            }
            let after = {
                let ledger = self.inner.entries.lock();
                (ledger.total, ledger.entries.len())
            };
            let progressed = report.writes.segments > 0
                || report.writes.tools > 0
                || !report.terminals.is_empty()
                || after.0 < before.0
                || after.1 < before.1;
            if !progressed {
                return false;
            }
        }
    }

    /// An attempt of `agent` whose hold could not be written; the agent stays Running in the DB and must not be claimed.
    pub fn quarantined(&self, agent_id: &str) -> bool {
        self.inner
            .entries
            .lock()
            .entries
            .values()
            .any(|entry| entry.agent_id == agent_id && entry.phase == Phase::Quarantined)
    }
}

async fn flush_every_tick(inner: Weak<Inner>) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        inner.tick().await;
    }
}
