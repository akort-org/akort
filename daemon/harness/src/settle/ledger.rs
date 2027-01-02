//! In-memory ledger of delivered turn attempts awaiting buffered writes and settlement.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::dispatched::{OUTPUT_MAY_BE_MISSING, earlier, unwritten};
use super::{
    ATTEMPT_CAP, AkortDaemon, Cursor, DispatchedGovernance, Entry, Inner, Ledger, OutageTerminal,
    Output, Phase, ProviderSignal, Scope, SettleTicket, TICK, TOTAL_CAP, Tally, TickReport,
    TurnAttempt, TurnGovernance, TurnOutcome, UsageSample, Watermark, cost, governance, is_due,
    matching,
};
use crate::pool::{PoolError, RuntimeAdapter, SessionLaunch};
use crate::session_store as store;
use crate::state::{AccountEndpoint, ActiveAttempt, AttemptPhase};

/// Attempts the runner delivered, keyed by `intent_key`; in memory, so a restarted daemon takes over an open one with [`TurnLedger::resume_tracking`].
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
    /// A ledger flushed every [`TICK`], and at once for a turn that ends, by its own task on the current runtime.
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        let mut ledger = Self::manual(daemon);
        ledger.flusher = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let mut flusher = ledger.flusher();
                let run = async move { while flusher.pass().await.is_some() {} };
                Some(runtime.spawn(run).abort_handle())
            }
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
                wake: Arc::new(Notify::new()),
                tick: tokio::sync::Mutex::new(false),
                outage: Mutex::new(None),
            }),
            flusher: None,
        }
    }

    pub(super) fn flusher(&self) -> Flusher {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Flusher {
            inner: Arc::downgrade(&self.inner),
            wake: Arc::clone(&self.inner.wake),
            ticker,
        }
    }

    /// The outage close L7a installs; without it a recorded signal settles normally.
    pub fn set_outage_terminal(&self, hook: OutageTerminal) {
        *self.inner.outage.lock() = Some(hook);
    }

    /// Recorded before `deliver_turn`, with the pin generation the claim was authorized at.
    pub fn expect(&self, agent_id: &str, attempt: &TurnAttempt, pin_generation: u64) {
        let mut ledger = self.inner.entries.lock();
        // Wakes nobody: what a replaced entry still held counts as dropped, so its runtime waits for its next line.
        ledger.discard(&attempt.intent_key);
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
                just_ended: false,
                tickets: Vec::new(),
                strikes: 0,
                phase: Phase::Normal,
                hold_failures: 0,
                truncated: None,
                model_verified: false,
                replayed: String::new(),
            },
        );
    }

    /// Takes over an attempt an earlier daemon process delivered, for every resume path: what it is checked against comes first, so that its first output already meets it, and tracking the runtime refuses leaves nothing behind.
    pub(crate) async fn resume_tracking(
        &self,
        agent_id: &str,
        attempt: &ActiveAttempt,
        adapter: &dyn RuntimeAdapter,
        launch: &SessionLaunch,
    ) -> Result<(), PoolError> {
        let turn = TurnAttempt {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
        };
        let earlier = match earlier(&self.inner.daemon, agent_id, attempt).await {
            Ok(earlier) => earlier,
            Err(error) => {
                tracing::error!(code = "resumed_turn_unreadable", agent_id, intent_key = %turn.intent_key, %error, "the stored state of an open turn could not be read; it is not resumed");
                return Err(PoolError::Launch(format!("open turn unreadable: {error}")));
            }
        };
        let replays = adapter.replays_turn_output();
        let lost = earlier.governance.is_lost();
        let may_miss =
            !lost && (earlier.output_released || (earlier.governance.is_strict() && !replays));
        self.inner
            .entries
            .lock()
            .governance
            .insert(turn.intent_key.clone(), earlier.governance);
        // Registered before adoption: a terminal callback for an unknown attempt is dropped, leaving the turn open forever.
        self.expect(agent_id, &turn, attempt.pin_generation);
        if let Some(entry) = self.inner.entries.lock().entries.get_mut(&turn.intent_key) {
            entry.cursor.rows = earlier.rows;
            if replays && !lost {
                entry.replayed.clone_from(&earlier.text);
            }
        }
        if may_miss && !earlier.text.contains(OUTPUT_MAY_BE_MISSING) {
            tracing::error!(code = "resumed_turn_output_missing", agent_id, intent_key = %turn.intent_key, "the runtime cannot repeat all output from before the restart; the turn's text says so");
            let notice = Output::Text(OUTPUT_MAY_BE_MISSING.to_owned());
            self.push_output(agent_id, &turn, notice).await;
        }
        self.started(&turn.intent_key).await;
        let provider_turn_id = match &attempt.phase {
            AttemptPhase::Accepted { provider_turn_id } => provider_turn_id.as_deref(),
            AttemptPhase::Reserved => None,
        };
        let tracked = adapter
            .resume_tracking(launch, &turn, provider_turn_id)
            .await;
        if let Err(error) = &tracked {
            tracing::warn!(code = "turn_tracking_not_resumed", agent_id, intent_key = %turn.intent_key, %error, "the runtime did not resume an open turn");
            self.forget(&turn.intent_key);
        }
        tracked
    }

    /// The dispatch ended without the runtime owning the turn; its buffers and any held terminal event are dropped unwritten.
    pub fn forget(&self, intent_key: &str) {
        let mut ledger = self.inner.entries.lock();
        ledger.governance.remove(intent_key);
        if ledger.discard(intent_key).is_some() {
            drop(ledger);
            self.inner.space.notify_waiters();
        }
    }

    /// Retains the admitted dispatch facts so the settle verifies the executed model against the dispatched policy.
    pub(crate) fn record_dispatched_governance(&self, intent_key: &str, gov: DispatchedGovernance) {
        self.inner.entries.lock().governance.insert(
            intent_key.to_owned(),
            TurnGovernance::Dispatched(Box::new(gov)),
        );
    }

    pub(crate) fn dispatched_governance(&self, intent_key: &str) -> Option<DispatchedGovernance> {
        match self.inner.entries.lock().governance.get(intent_key)? {
            TurnGovernance::Dispatched(governance) => Some((**governance).clone()),
            TurnGovernance::Lost(_) => None,
        }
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

    /// The outbox committed the dispatch; buffered output flushes from the next tick, a held terminal event at once. Never waits.
    pub async fn started(&self, intent_key: &str) {
        let mut ledger = self.inner.entries.lock();
        if let Some(entry) = ledger.entries.get_mut(intent_key) {
            let ends = !entry.started && entry.terminal.is_some();
            entry.started = true;
            if ends {
                self.inner.mark_ended(entry);
            }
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
                    .is_some_and(TurnGovernance::is_strict);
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
                let output = match output {
                    Output::Text(text) if !entry.replayed.is_empty() => {
                        match unwritten(&mut entry.replayed, text) {
                            Some(text) => Output::Text(text),
                            None => return,
                        }
                    }
                    output => output,
                };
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
                    whole if room >= cost(&whole) => (Some(whole), None),
                    whole => (None, Some(whole)),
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

    /// Enqueues the terminal event and returns; a pass applies it once the attempt started and drained ([`Self::ticket`] awaits that).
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
            TurnOutcome::Ended(why) => {
                tracing::warn!(agent_id, ?attempt, %why, "akort ended the turn");
            }
            TurnOutcome::Completed | TurnOutcome::Cancelled => {}
        }
        if entry.terminal.is_some() {
            tracing::warn!(agent_id, ?attempt, "the turn already ended; ignored");
            return;
        }
        entry.terminal = Some(outcome);
        if entry.started {
            self.inner.mark_ended(entry);
        }
    }

    /// One flush, one host tx: every ready attempt in its own savepoint.
    pub async fn tick(&self) -> TickReport {
        self.inner.pass(Scope::All).await
    }

    /// Writes what `agent_id`'s attempts may write now; `true` only if nothing of them is left in memory. It never waits for a held turn, and no other agent's output or failure counts.
    pub async fn flush_agent_durably(&self, agent_id: &str) -> bool {
        loop {
            let before = self.backlog(agent_id);
            if !before.due {
                return self.flushed(agent_id, &before);
            }
            let report = self.tick().await;
            if report.failed || report.faults.iter().any(|key| before.keys.contains(key)) {
                return false;
            }
            let after = self.backlog(agent_id);
            let progressed = after.cost < before.cost || after.keys.len() < before.keys.len();
            if !progressed {
                return self.flushed(agent_id, &after);
            }
        }
    }

    /// The answer of a flush; `true` lets the runtime forget every line so far, dropped ones too.
    fn flushed(&self, agent_id: &str, left: &Backlog) -> bool {
        if !left.holds {
            self.inner.entries.lock().dropped.remove(agent_id);
        }
        !left.holds
    }

    /// Resolves once all held output of `agent_id` is committed, or its loss is; after a drop only the next flush decides. Writes nothing itself; cancel safe.
    pub(crate) async fn agent_written(&self, agent_id: &str) {
        loop {
            let passed = self.inner.space.notified();
            tokio::pin!(passed);
            passed.as_mut().enable();
            let left = self.backlog(agent_id);
            if !left.holds && !left.dropped {
                return;
            }
            passed.await;
        }
    }

    fn backlog(&self, agent_id: &str) -> Backlog {
        let ledger = self.inner.entries.lock();
        let mut backlog = Backlog::default();
        for (key, entry) in &ledger.entries {
            if entry.agent_id != agent_id {
                continue;
            }
            let strict = ledger
                .governance
                .get(key)
                .is_some_and(TurnGovernance::is_strict);
            backlog.keys.insert(key.clone());
            backlog.cost += entry.pending_cost;
            backlog.due |= is_due(entry, strict);
            backlog.holds |= holds(entry);
        }
        backlog.dropped = ledger.dropped.contains(agent_id);
        backlog
    }

    /// Stores on each of `agent_id`'s attempts with unwritten output that its runtime no longer keeps that output; `false` if that failed.
    pub(crate) async fn release_unwritten(&self, agent_id: &str) -> bool {
        let held: BTreeSet<String> = {
            let ledger = self.inner.entries.lock();
            let entries = ledger.entries.iter();
            entries
                .filter(|(_, entry)| entry.agent_id == agent_id && holds(entry))
                .map(|(key, _)| key.clone())
                .collect()
        };
        let agent = agent_id.to_owned();
        let stored = store::write(&self.inner.daemon, move |tx| {
            let meta = tx.internal().agents.get_mut(&agent);
            if let Some(stored) = meta.and_then(|meta| meta.attempt_governance.as_mut())
                && held.contains(&stored.intent_key)
            {
                stored.output_released = true;
            }
            Ok(())
        })
        .await;
        if let Err(error) = &stored {
            // The caller retries, and reports the failure once.
            tracing::debug!(code = "output_release_not_stored", agent_id, %error, "the runtime keeps its output: a restart could not tell that some was lost");
        }
        stored.is_ok()
    }

    /// Drains ready buffered output and terminals of every agent across `TICK_BYTES` chunks; returns `false` if any write failed or stalled, and `true` says nothing about output that is held.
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

/// What the ledger keeps in memory for one agent.
#[derive(Default)]
struct Backlog {
    keys: BTreeSet<String>,
    cost: usize,
    /// Some of it can be written now.
    due: bool,
    /// Some of it is not written yet.
    holds: bool,
    /// Some of it was dropped since the last flush that answered `true`.
    dropped: bool,
}

impl Ledger {
    /// Removes an attempt that did not end, and remembers if unwritten output went with it.
    fn discard(&mut self, key: &str) -> Option<Entry> {
        let entry = self.remove(key)?;
        if holds(&entry) {
            self.dropped.insert(entry.agent_id.clone());
        }
        Some(entry)
    }
}

/// Whether output, a count of dropped output or the end of `entry` exists only in memory; a quarantined attempt is over and never written.
fn holds(entry: &Entry) -> bool {
    entry.phase != Phase::Quarantined
        && (!entry.pending.is_empty() || entry.truncated.is_some() || entry.terminal.is_some())
}

/// Runs the passes of a ledger: everything each [`TICK`], and in between only turns that just ended.
pub(super) struct Flusher {
    inner: Weak<Inner>,
    pub(super) wake: Arc<Notify>,
    ticker: tokio::time::Interval,
}

impl Flusher {
    /// Waits until a pass is due; cancel safe.
    pub(super) async fn due(&mut self) -> Scope {
        tokio::select! {
            biased;
            _ = self.ticker.tick() => Scope::All,
            () = self.wake.notified() => Scope::Ended,
        }
    }

    /// Runs the next due pass; `None` once the ledger is gone.
    pub(super) async fn pass(&mut self) -> Option<TickReport> {
        let scope = self.due().await;
        Some(self.inner.upgrade()?.pass(scope).await)
    }
}
