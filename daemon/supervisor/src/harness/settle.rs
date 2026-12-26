//! The one bounded writer for turn output and settlement: one host tx per tick, each attempt in its own savepoint so a failure is only its own.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::ProviderSignal;
use super::pool::{
    NotRun, QuotaWindowSample, ToolCallEvent, TurnAttempt, TurnObserver, TurnOutcome,
};
use super::transcript::{Cursor, Output, RowWrites, SEGMENT_BYTES, write_in_tx};
use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection};
use crate::mcp::advisories::{CommandSample, UsageSample};
use crate::routing::governance::{
    self, ApprovalRequester, ChainEntry, DispatchKind, EffectivePolicy, GovernanceError,
    GovernanceInput,
};
use crate::state::{
    AccountEndpoint, ActiveAttempt, AgentHold, AttemptKey, AttemptKind, AttemptPhase, HoldReason,
};
use crate::storage::Tx;
pub use crate::turns::OutageClose;
pub(crate) use crate::turns::{accept_attempt_in_tx, clear_attempt_in_tx, record_usage_in_tx};

/// One host tx per tick, committed or rolled back, recovery included.
pub const TICK: Duration = Duration::from_millis(250);
/// Budget one attempt may write per tick, in [`cost`] units: text bytes, and [`TOOL_COST`] per tool row.
pub const TICK_BYTES: usize = 64 * 1024;
/// Tool rows per attempt per tick.
pub const TICK_TOOLS: usize = 16;
/// A tool row's share of the tick budget, so it caps rows as well as bytes.
pub const TOOL_COST: usize = TICK_BYTES / TICK_TOOLS;
/// A healthy attempt settles within this many ticks of its terminal, plus one per unattributable whole-tx rollback, whatever its batchmates do.
pub const DRAIN_TICKS: usize = 16;
/// Producers of one attempt wait at this buffered cost; a tick that does not drain consumes more than `TICK_BYTES - TOOL_COST`.
pub const ATTEMPT_CAP: usize = DRAIN_TICKS * (TICK_BYTES - TOOL_COST);
/// Producers of every attempt wait at this buffered cost.
pub const TOTAL_CAP: usize = 32 * 1024 * 1024;
/// Consecutive own-savepoint failures that poison an attempt: its output is only counted from then on, and with its terminal that tick's tx writes the hold (≤ N+1 ticks after its last committed slice).
pub const POISON_AFTER: u32 = 2;
/// Failed hold savepoints after which an attempt is quarantined in memory and no longer retried.
pub const HOLD_ATTEMPTS: u32 = 3;

/// What one unit of output charges against the caps and the tick budget.
pub fn cost(output: &Output) -> usize {
    match output {
        Output::Text(text) => text.len(),
        Output::Tool { .. } => TOOL_COST,
    }
}

pub type OutageTerminal = Arc<dyn Fn(&mut Tx, &OutageClose) -> Result<(), Rejection> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Normal,
    /// Its own savepoint failed [`POISON_AFTER`] ticks running; output is only counted, and once the terminal arrives each tick retries only its hold.
    Poisoned,
    /// Every hold write failed; only a compact record stays in memory, never retried.
    Quarantined,
}

/// A delivered attempt: its buffered output, attempt-keyed usage and terminal event.
struct Entry {
    agent_id: String,
    attempt: TurnAttempt,
    pin_generation: u64,
    /// The outbox committed the dispatch; output is persisted and the turn settled only from then on.
    started: bool,
    pending: VecDeque<Output>,
    pending_cost: usize,
    cursor: Cursor,
    /// Every usage sample of the attempt; written with its settle so accounting and watermark commit together.
    usage: Vec<UsageSample>,
    watermark: Option<Watermark>,
    signal: Option<ProviderSignal>,
    /// The terminal event; held until `started` and until the output drains.
    terminal: Option<TurnOutcome>,
    tickets: Vec<oneshot::Sender<Settled>>,
    /// Consecutive committed ticks in which the attempt's own savepoint failed.
    strikes: u32,
    phase: Phase,
    hold_failures: u32,
    /// Set once poisoned, or once a held strict turn overflows its cap: what the dropped tail would have written.
    truncated: Option<Tally>,
    /// A strict turn's executed model passed verification; its held output may now be written.
    model_verified: bool,
}

/// How a terminal event left the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Settled,
    /// A fence proved the turn moved on (stale or ownership-uncertain); never retried, output kept.
    Dropped,
    OutageClosed,
    /// Its own settle failed [`POISON_AFTER`] ticks running; the agent carries a durable `SettleFailed` hold.
    Held,
    /// A strict executed-model mismatch: the guardrail is recorded, the turn is not settled and the agent is Failed.
    MismatchBlocked,
}

/// The admitted dispatch facts and the policy in force when the turn was dispatched (F228).
#[derive(Debug, Clone)]
pub(crate) struct DispatchedGovernance {
    pub(crate) policy: EffectivePolicy,
    pub(crate) mission_id: String,
    pub(crate) agent_id: String,
    pub(crate) plan_node_id: Option<String>,
    pub(crate) role: String,
    pub(crate) route: v1::RouteTarget,
    pub(crate) adapter_key: String,
    pub(crate) account_id: String,
    pub(crate) endpoint_fingerprint: Option<String>,
    pub(crate) chain_entry: ChainEntry,
}

impl DispatchedGovernance {
    pub(crate) fn input(&self) -> GovernanceInput<'_> {
        GovernanceInput {
            kind: DispatchKind::WarmReuse,
            requester: ApprovalRequester {
                mission_id: &self.mission_id,
                agent_id: &self.agent_id,
            },
            role: &self.role,
            route: &self.route,
            adapter_key: &self.adapter_key,
            dispatch_account_key: &self.account_id,
            endpoint_fingerprint: self.endpoint_fingerprint.as_deref(),
            chain_entry: self.chain_entry,
            standard_primary_model: None,
        }
    }
}

/// F559: a reviewer role or a policy-gated model; its output is held unwritten until the executed model verifies.
fn is_strict_governance(gov: &DispatchedGovernance) -> bool {
    governance::is_strict_role(&gov.role) || gov.policy.is_gated()
}

/// Resolves when the attempt's terminal event leaves the ledger in a committed tick; `None` if it was forgotten.
pub struct SettleTicket(oneshot::Receiver<Settled>);

impl SettleTicket {
    pub async fn wait(self) -> Option<Settled> {
        self.0.await.ok()
    }

    /// The outcome if a committed tick already resolved it, without waiting.
    pub fn try_settled(&mut self) -> Option<Settled> {
        self.0.try_recv().ok()
    }
}

/// What one tick did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    /// Host txs the tick ran, committed or rolled back: at most one.
    pub transactions: usize,
    /// The tx rolled back whole without blame (commit or IO); every attempt replays next tick, unstruck.
    pub failed: bool,
    /// Attempts whose own savepoint, slice or hold, failed in this committed tick.
    pub faults: Vec<String>,
    pub writes: RowWrites,
    /// Time spent inside the tick tx, savepoint flushes included, before the final flush and commit.
    pub in_tx: Duration,
    pub terminals: Vec<(String, Settled)>,
}

/// The next piece of an attempt's output and, once it drains, its terminal.
struct Slice {
    cursor: Cursor,
    rows: Vec<Output>,
    /// Whole front units consumed, then bytes of a partly consumed front text.
    whole: usize,
    partial: usize,
    terminal: Option<Terminal>,
    /// The terminal evidence the executed model is verified against before this slice writes anything.
    verify: Option<Terminal>,
}

struct Terminal {
    usage: Vec<UsageSample>,
    watermark: Option<Watermark>,
    signal: Option<ProviderSignal>,
    /// Set when the turn failed and left nothing in the thread.
    unanswered: Option<Unanswered>,
}

/// Why a failed turn left nothing; the provider's own words stay in the log.
enum Unanswered {
    NotRun(NotRun),
    Failed { http_status: Option<u16> },
}

/// What a `SettleFailed` hold records instead of the settle: the usage and the size of the unwritten tail.
struct HoldPlan {
    usage: Vec<UsageSample>,
    truncated: Tally,
}

/// Bytes and rows output would have written, packed on UTF-8 boundaries exactly as the transcript writer packs it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tally {
    bytes: u64,
    rows: u32,
    /// Room left in the open text segment.
    room: usize,
}

impl Tally {
    /// Continues the attempt's committed open segment, as its next slice would.
    fn after(cursor: &Cursor) -> Self {
        Self {
            room: cursor
                .open
                .as_ref()
                .map_or(0, |open| SEGMENT_BYTES.saturating_sub(open.len)),
            ..Self::default()
        }
    }

    fn add(&mut self, output: &Output) {
        match output {
            Output::Text(text) => {
                self.bytes += text.len() as u64;
                let mut rest = text.as_str();
                while !rest.is_empty() {
                    let take = rest.floor_char_boundary(self.room);
                    if take == 0 {
                        self.rows += 1;
                        self.room = SEGMENT_BYTES;
                        continue;
                    }
                    self.room -= take;
                    rest = &rest[take..];
                }
            }
            Output::Tool { key, summary } => {
                self.bytes += (key.len() + summary.len()) as u64;
                self.rows += 1;
                self.room = 0;
            }
        }
    }
}

/// One attempt's work in a tick: its slice, then the hold if the slice fails and that poisons it; a poisoned attempt has no slice.
struct Plan {
    key: String,
    agent_id: String,
    attempt: TurnAttempt,
    pin_generation: u64,
    slice: Option<Slice>,
    hold: Option<HoldPlan>,
    governance: Option<DispatchedGovernance>,
}

enum Outcome {
    Wrote {
        cursor: Cursor,
        writes: RowWrites,
        settled: Option<Settled>,
        verified: bool,
    },
    Struck,
    Hold(HoldOutcome),
}

enum HoldOutcome {
    Resolved(Settled),
    /// Same turn and pin, ownership not reconciled yet.
    Deferred,
    Failed,
}

struct Inner {
    daemon: Arc<AkortDaemon>,
    entries: Mutex<Ledger>,
    space: Notify,
    /// Serializes ticks.
    tick: tokio::sync::Mutex<()>,
    outage: Mutex<Option<OutageTerminal>>,
}

#[derive(Default)]
struct Ledger {
    entries: HashMap<String, Entry>,
    total: usize,
    /// Admitted dispatch facts per intent; evicted when the attempt settles or is forgotten.
    governance: BTreeMap<String, DispatchedGovernance>,
}

impl Ledger {
    fn remove(&mut self, key: &str) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        self.total -= entry.pending_cost;
        Some(entry)
    }

    /// Resolves the terminal after its tx committed; a hold's unwritten tail and usage leave memory, recorded only in the hold.
    fn finish(&mut self, key: &str, settled: Settled) {
        self.governance.remove(key);
        if let Some(entry) = self.remove(key) {
            if settled == Settled::Settled
                && entry.phase == Phase::Normal
                && let Some(tail) = entry.truncated
            {
                tracing::warn!(
                    key,
                    bytes = tail.bytes,
                    rows = tail.rows,
                    "held strict output overflowed its cap; the tail was counted, not written"
                );
            }
            for ticket in entry.tickets {
                let _ = ticket.send(settled);
            }
        }
    }
}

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

fn matching<'a>(
    ledger: &'a mut Ledger,
    agent_id: &str,
    attempt: &TurnAttempt,
) -> Option<&'a mut Entry> {
    ledger
        .entries
        .get_mut(&attempt.intent_key)
        .filter(|entry| entry.agent_id == agent_id && entry.attempt == *attempt)
}

/// The next slice of `entry`'s output within [`TICK_BYTES`]; text splits only on UTF-8 boundaries, tool rows never overrun.
fn slice(entry: &Entry) -> Slice {
    let mut slice = Slice {
        cursor: entry.cursor.clone(),
        rows: Vec::new(),
        whole: 0,
        partial: 0,
        terminal: None,
        verify: None,
    };
    let mut budget = TICK_BYTES;
    let last = entry.pending.len().saturating_sub(1);
    for (index, output) in entry.pending.iter().enumerate() {
        match output {
            // The back text may still grow by coalescing, so it is consumed by length, never as a whole unit.
            Output::Text(text) if text.len() > budget || index == last => {
                let take = text.floor_char_boundary(budget);
                if take > 0 {
                    slice.rows.push(Output::Text(text[..take].to_owned()));
                    slice.partial = take;
                }
                break;
            }
            output if cost(output) > budget => break,
            output => {
                budget -= cost(output);
                slice.rows.push(output.clone());
                slice.whole += 1;
            }
        }
    }
    let drains = slice.whole == entry.pending.len()
        || (slice.whole == last
            && matches!(entry.pending.back(), Some(Output::Text(text)) if text.len() == slice.partial));
    if drains && entry.terminal.is_some() {
        slice.terminal = Some(terminal_of(entry));
    }
    slice
}

fn terminal_of(entry: &Entry) -> Terminal {
    Terminal {
        usage: entry.usage.clone(),
        watermark: entry.watermark.clone(),
        signal: entry.signal.clone(),
        unanswered: match &entry.terminal {
            _ if entry.cursor.rows != 0 || !entry.pending.is_empty() => None,
            Some(TurnOutcome::Failed(_)) => Some(Unanswered::Failed {
                http_status: entry.signal.as_ref().and_then(|signal| signal.http_status),
            }),
            Some(TurnOutcome::NotRun(why)) => Some(Unanswered::NotRun(why.clone())),
            Some(TurnOutcome::Completed | TurnOutcome::Cancelled) | None => None,
        },
    }
}

/// The hold that replaces the settle: every usage sample, and the whole unwritten tail counted, never written.
fn hold_plan(entry: &Entry) -> HoldPlan {
    let mut truncated = entry
        .truncated
        .unwrap_or_else(|| Tally::after(&entry.cursor));
    for output in &entry.pending {
        truncated.add(output);
    }
    HoldPlan {
        usage: entry.usage.clone(),
        truncated,
    }
}

/// Stops buffering a poisoned attempt: its tail becomes counts, so producers never wait on it; returns the released charge.
fn truncate(entry: &mut Entry) -> usize {
    let truncated = entry
        .truncated
        .get_or_insert_with(|| Tally::after(&entry.cursor));
    for output in entry.pending.drain(..) {
        truncated.add(&output);
    }
    std::mem::take(&mut entry.pending_cost)
}

/// What `entry` does this tick, if anything; the hold is planned only when one more own failure poisons it.
fn plan(key: &str, entry: &Entry, governance: Option<&DispatchedGovernance>) -> Option<Plan> {
    let ready = entry.started && entry.terminal.is_some();
    let strict = governance.is_some_and(is_strict_governance);
    let (slice, hold) = match entry.phase {
        Phase::Quarantined => return None,
        _ if !entry.started => return None,
        Phase::Poisoned if ready => (None, Some(hold_plan(entry))),
        Phase::Poisoned => return None,
        Phase::Normal if !ready && (strict || entry.pending.is_empty()) => return None,
        Phase::Normal => {
            let mut next = slice(entry);
            next.verify = match (governance, strict) {
                (None, _) => None,
                (Some(_), true) => (!entry.model_verified).then(|| terminal_of(entry)),
                (Some(_), false) => next.terminal.as_ref().map(|_| terminal_of(entry)),
            };
            (
                Some(next),
                (ready && entry.strikes + 1 >= POISON_AFTER).then(|| hold_plan(entry)),
            )
        }
    };
    Some(Plan {
        key: key.to_owned(),
        agent_id: entry.agent_id.clone(),
        attempt: entry.attempt.clone(),
        pin_generation: entry.pin_generation,
        slice,
        hold,
        governance: governance.cloned(),
    })
}

/// A tx the savepoint machinery could not keep is rolled back whole and replayed, blaming no attempt.
fn abandon(error: DaemonError) -> Rejection {
    tracing::error!(%error, "transcript tick tx unusable; rolled back whole");
    crate::error::issue(akort_proto::v1::IssueCode::Unsupported)
}

/// The attempt's slice and, once it drains, its usage, watermark, settle and rotation arming; all or nothing in its savepoint.
fn write_slice(
    tx: &mut Tx,
    plan: &Plan,
    slice: &Slice,
    outage: Option<&OutageTerminal>,
) -> Result<Outcome, DaemonError> {
    let mut verified = false;
    if let (Some(evidence), Some(gov)) = (&slice.verify, &plan.governance) {
        let unwritten = |settled| Outcome::Wrote {
            cursor: slice.cursor.clone(),
            writes: RowWrites::default(),
            settled: Some(settled),
            verified: false,
        };
        let strict = is_strict_governance(gov);
        match fence(tx, &plan.agent_id, &plan.attempt, plan.pin_generation)? {
            // F564: a provider that dropped before reporting a model leaves a strict turn unverifiable; the outage still closes it, unwritten.
            Fence::Current
                if strict
                    && evidence.signal.is_some()
                    && outage.is_some()
                    && reported_models(&evidence.usage).is_empty() =>
            {
                account_in_tx(tx, &plan.agent_id, evidence)?;
                let settled = settle_in_tx(
                    tx,
                    &plan.agent_id,
                    &plan.attempt,
                    plan.pin_generation,
                    evidence,
                    outage,
                )?;
                return Ok(unwritten(settled));
            }
            Fence::Current
                if executed_model_blocked(
                    tx,
                    &plan.agent_id,
                    &plan.attempt,
                    gov,
                    &evidence.usage,
                )? =>
            {
                // F521/F559: an unverified model's output never reaches the transcript; its usage and guardrail still commit.
                account_in_tx(tx, &plan.agent_id, evidence)?;
                mark_unanswered(tx, &plan.agent_id, &plan.attempt, evidence)?;
                return Ok(unwritten(Settled::MismatchBlocked));
            }
            Fence::Current => verified = true,
            // A strict turn that can no longer be verified is settled unwritten, never published.
            _ if strict => {
                account_in_tx(tx, &plan.agent_id, evidence)?;
                let settled = settle_in_tx(
                    tx,
                    &plan.agent_id,
                    &plan.attempt,
                    plan.pin_generation,
                    evidence,
                    outage,
                )?;
                return Ok(unwritten(settled));
            }
            _ => {}
        }
    }
    let (cursor, writes) = write_in_tx(
        tx,
        &plan.agent_id,
        &plan.attempt,
        slice.cursor.clone(),
        &slice.rows,
    )?;
    let settled = match &slice.terminal {
        Some(terminal) => {
            account_in_tx(tx, &plan.agent_id, terminal)?;
            Some(settle_in_tx(
                tx,
                &plan.agent_id,
                &plan.attempt,
                plan.pin_generation,
                terminal,
                outage,
            )?)
        }
        None => None,
    };
    Ok(Outcome::Wrote {
        cursor,
        writes,
        settled,
        verified,
    })
}

fn hold_savepoint(tx: &mut Tx, plan: &Plan, hold: &HoldPlan) -> Result<HoldOutcome, DaemonError> {
    let held = tx.savepoint(|tx| {
        hold_in_tx(tx, &plan.agent_id, &plan.attempt, plan.pin_generation, hold)
            .map_err(DaemonError::from)
    })?;
    Ok(match held {
        Ok(Some(settled)) => HoldOutcome::Resolved(settled),
        Ok(None) => HoldOutcome::Deferred,
        Err(fault) => {
            tracing::warn!(key = %plan.key, %fault, "settle-failed hold refused; retried next tick");
            HoldOutcome::Failed
        }
    })
}

/// Every plan in order, each in its own savepoint; only an unusable tx fails the whole tick.
fn run_tick(
    tx: &mut Tx,
    plans: &[Plan],
    outage: Option<&OutageTerminal>,
) -> Result<Vec<Outcome>, Rejection> {
    let mut outcomes = Vec::with_capacity(plans.len());
    for plan in plans {
        let failed = match &plan.slice {
            Some(slice) => {
                match tx
                    .savepoint(|tx| write_slice(tx, plan, slice, outage))
                    .map_err(abandon)?
                {
                    Ok(wrote) => {
                        outcomes.push(wrote);
                        continue;
                    }
                    Err(fault) => {
                        tracing::warn!(key = %plan.key, %fault, "attempt savepoint rolled back; struck");
                        true
                    }
                }
            }
            None => false,
        };
        outcomes.push(match &plan.hold {
            Some(hold) => Outcome::Hold(hold_savepoint(tx, plan, hold).map_err(abandon)?),
            None if failed => Outcome::Struck,
            None => unreachable!("a plan without a slice always carries its hold"),
        });
    }
    Ok(outcomes)
}

impl Inner {
    async fn tick(&self) -> TickReport {
        let _serial = self.tick.lock().await;
        let plans: Vec<Plan> = {
            let ledger = self.entries.lock();
            ledger
                .entries
                .iter()
                .filter_map(|(key, entry)| plan(key, entry, ledger.governance.get(key)))
                .collect()
        };
        let mut report = TickReport::default();
        if plans.is_empty() {
            return report;
        }
        report.transactions = 1;
        let ticked = std::time::Instant::now();
        let outage = self.outage.lock().clone();
        let committed = self
            .daemon
            .host(move |tx| {
                let begun = std::time::Instant::now();
                let outcomes = run_tick(tx, &plans, outage.as_ref())?;
                Ok((plans, outcomes, begun.elapsed()))
            })
            .await;
        let outcome = match committed {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(rejection)) => Err(format!("{:?}", rejection.issue())),
            Err(status) => Err(status.to_string()),
        };
        let (plans, outcomes, in_tx) = match outcome {
            Ok(done) => done,
            Err(reason) => {
                tracing::warn!(%reason, "transcript tick rolled back whole; its buffers replay next tick, no attempt struck");
                report.failed = true;
                return report;
            }
        };
        report.in_tx = in_tx;
        tracing::debug!(?in_tx, total = ?ticked.elapsed(), "transcript tick committed");
        let mut ledger = self.entries.lock();
        for (plan, outcome) in plans.iter().zip(outcomes) {
            let Some(entry) = ledger.entries.get_mut(&plan.key) else {
                continue;
            };
            let mut released = 0;
            let settled = match outcome {
                Outcome::Wrote {
                    cursor,
                    writes,
                    settled,
                    verified,
                } => {
                    entry.model_verified |= verified;
                    let slice = plan.slice.as_ref().expect("a written plan has a slice");
                    let drained = entry
                        .pending
                        .drain(..slice.whole)
                        .map(|o| cost(&o))
                        .sum::<usize>()
                        + slice.partial;
                    if slice.partial > 0
                        && let Some(Output::Text(front)) = entry.pending.front_mut()
                    {
                        front.drain(..slice.partial);
                        if front.is_empty() {
                            entry.pending.pop_front();
                        }
                    }
                    entry.pending_cost -= drained;
                    entry.cursor = cursor;
                    entry.strikes = 0;
                    ledger.total -= drained;
                    report.writes.segments += writes.segments;
                    report.writes.tools += writes.tools;
                    settled
                }
                Outcome::Struck => {
                    entry.strikes += 1;
                    report.faults.push(plan.key.clone());
                    if entry.strikes >= POISON_AFTER {
                        tracing::warn!(key = %plan.key, "output keeps failing; counting it instead of buffering until the terminal");
                        entry.phase = Phase::Poisoned;
                        released = truncate(entry);
                    }
                    None
                }
                Outcome::Hold(held) => {
                    if plan.slice.is_some() || matches!(held, HoldOutcome::Failed) {
                        report.faults.push(plan.key.clone());
                    }
                    entry.phase = Phase::Poisoned;
                    released = truncate(entry);
                    match held {
                        HoldOutcome::Resolved(settled) => Some(settled),
                        HoldOutcome::Deferred => None,
                        HoldOutcome::Failed => {
                            entry.hold_failures += 1;
                            if entry.hold_failures >= HOLD_ATTEMPTS {
                                tracing::error!(key = %plan.key, "settle-failed hold could not be written; quarantined, the turn stays open");
                                entry.phase = Phase::Quarantined;
                                entry.watermark = None;
                                entry.signal = None;
                            }
                            None
                        }
                    }
                }
            };
            ledger.total -= released;
            if let Some(settled) = settled {
                report.terminals.push((plan.key.clone(), settled));
                ledger.finish(&plan.key, settled);
            }
        }
        drop(ledger);
        self.space.notify_waiters();
        // A committed terminal may have cleared the attempt that gates an agent's queued Sends.
        if !report.terminals.is_empty() {
            crate::internal::outbox_notify(&self.daemon).notify_one();
        }
        report
    }
}

/// The cumulative total a runtime thread had counted when an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watermark {
    pub account_key: String,
    pub thread_id: String,
    pub total: u64,
}

/// Writes the attempt's usage rows and raises its thread watermark in the settling tx, so neither commits without the other.
fn account_in_tx(tx: &mut Tx, agent_id: &str, terminal: &Terminal) -> Result<(), Rejection> {
    record_usage_in_tx(tx, agent_id, &terminal.usage)?;
    if let Some(watermark) = &terminal.watermark {
        advance_watermark_in_tx(tx, watermark);
    }
    Ok(())
}

/// Raises the thread's committed total, never lowering it, in the tx that settles the attempt.
fn advance_watermark_in_tx(tx: &mut Tx, watermark: &Watermark) {
    match tx.internal().accounts.get_mut(&watermark.account_key) {
        Some(account) => {
            let total = account
                .codex_thread_totals
                .entry(watermark.thread_id.clone())
                .or_default();
            *total = (*total).max(watermark.total);
        }
        None => {
            tracing::warn!(account = %watermark.account_key, "usage watermark for an unknown account dropped")
        }
    }
}

/// Why a settle or hold may not proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    Current,
    /// A different turn, generation or pin: the attempt is over.
    Superseded,
    /// Same turn and pin, but ownership is not reconciled yet (an overlay or claimed effect); may pass later.
    Unreconciled,
}

/// Read-only mirror of `settle_turn_boundary`'s fences.
fn fence(
    tx: &Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
) -> Result<Fence, Rejection> {
    let Some(meta) = tx.internal_ref().agents.get(agent_id) else {
        return Ok(Fence::Superseded);
    };
    let pin = tx
        .get::<akort_proto::v1::Pin>(agent_id)
        .map(|pin| pin.generation);
    if attempt.turn_id.is_empty()
        || meta.turn_id != attempt.turn_id
        || attempt.turn_generation == 0
        || meta.turn_generation != attempt.turn_generation
        || pin != Some(pin_generation)
    {
        return Ok(Fence::Superseded);
    }
    Ok(match crate::scheduler::turn_reconciled(tx, agent_id)? {
        true => Fence::Current,
        false => Fence::Unreconciled,
    })
}

/// Settles after the read-only pre-check and `write_slice`'s executed-model check: the outage close, or the turn
/// boundary and its hooks, the attempt cleared, rotation armed.
fn settle_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
    terminal: &Terminal,
    outage: Option<&OutageTerminal>,
) -> Result<Settled, Rejection> {
    match fence(tx, agent_id, attempt, pin_generation)? {
        Fence::Current => {}
        Fence::Superseded => {
            tracing::warn!(agent_id, ?attempt, "superseded settle; its attempt cleared");
            clear_attempt_in_tx(tx, agent_id, |active| is_attempt(active, attempt));
            return Ok(Settled::Dropped);
        }
        Fence::Unreconciled => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "ownership-uncertain settle; dropped, attempt held"
            );
            return Ok(Settled::Dropped);
        }
    }
    if let (Some(signal), Some(close)) = (&terminal.signal, outage) {
        close(
            tx,
            &OutageClose {
                agent_id,
                attempt,
                pin_generation,
                signal,
            },
        )?;
        return Ok(Settled::OutageClosed);
    }
    crate::mission::settle_turn(
        tx,
        agent_id,
        &attempt.turn_id,
        attempt.turn_generation,
        pin_generation,
    )?;
    mark_unanswered(tx, agent_id, attempt, terminal)?;
    if let Some(active) = clear_attempt_in_tx(tx, agent_id, |active| {
        active.intent_key == attempt.intent_key
    }) {
        crate::mission::rotation::arm_on_settle_in_tx(
            tx,
            agent_id,
            &active,
            terminal.usage.last(),
        )?;
    }
    Ok(Settled::Settled)
}

/// Says in the thread that a failed turn left nothing there, whatever its settle or model check decided.
fn mark_unanswered(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    terminal: &Terminal,
) -> Result<(), Rejection> {
    let harness = || {
        tx.get::<v1::Pin>(agent_id)
            .and_then(|pin| pin.route.as_ref())
            .map_or("the agent", |route| route.harness_key.as_str())
    };
    let reason = match &terminal.unanswered {
        None => return Ok(()),
        Some(Unanswered::NotRun(why)) => why.to_string(),
        Some(Unanswered::Failed {
            http_status: Some(status),
        }) => format!("{} failed (HTTP {status})", harness()),
        Some(Unanswered::Failed { http_status: None }) => {
            format!("{} failed before it answered", harness())
        }
    };
    crate::mission::delivery::mark_unanswered(tx, agent_id, &attempt.turn_id, &reason)
}

/// The distinct models the provider reported; an empty model_key is an unreported field (see `CallUsage`), not an executed model.
fn reported_models(usage: &[UsageSample]) -> BTreeSet<&str> {
    usage
        .iter()
        .filter_map(|sample| sample.call.as_ref())
        .map(|call| call.model_key.as_str())
        .filter(|model| !model.is_empty())
        .collect()
}

/// F521: checks every reported model against the dispatched policy; a strict mismatch, missing evidence on a strict or
/// gated turn, or an unverifiable tuple fails the agent.
fn executed_model_blocked(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    gov: &DispatchedGovernance,
    usage: &[UsageSample],
) -> Result<bool, Rejection> {
    let authorized = gov.input();
    let mut executed = reported_models(usage);
    // No evidence verifies as the empty model: a strict or gated turn then fails closed, a lenient one passes unrecorded.
    if executed.is_empty()
        && matches!(
            governance::executed_model_check(&authorized, &gov.policy, ""),
            Err(GovernanceError::ExecutedModelMismatch(_))
        )
    {
        executed.insert("");
    }
    for model in executed {
        let reason = match governance::record_executed_model_check(
            tx,
            &gov.mission_id,
            gov.plan_node_id.as_deref(),
            &authorized,
            &gov.policy,
            model,
        ) {
            Ok(_) => continue,
            Err(GovernanceError::Db(error)) => {
                tracing::error!(agent_id, ?attempt, %error, "executed model check not recorded; retried next tick");
                return Err(crate::error::issue(v1::IssueCode::Unsupported));
            }
            Err(error) => error.to_string(),
        };
        clear_attempt_in_tx(tx, agent_id, |active| {
            active.intent_key == attempt.intent_key
        });
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.turn_settled = true;
        }
        crate::mission::set_agent_state(tx, agent_id, v1::AgentState::Failed)?;
        if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), agent_id) {
            crate::mission::refresh_mission(tx, &mission_id);
        }
        tracing::error!(agent_id, ?attempt, %reason, "executed model refused; turn not settled, agent failed");
        return Ok(true);
    }
    Ok(false)
}

/// True when `active` is exactly `attempt`: same intent and the same turn it was reserved for.
fn is_attempt(active: &ActiveAttempt, attempt: &TurnAttempt) -> bool {
    active.intent_key == attempt.intent_key
        && active.turn_id == attempt.turn_id
        && active.turn_generation == attempt.turn_generation
}

/// Durable `SettleFailed` hold, fenced like the settle it replaces; `None` defers it to a later tick.
fn hold_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
    hold: &HoldPlan,
) -> Result<Option<Settled>, Rejection> {
    match fence(tx, agent_id, attempt, pin_generation)? {
        Fence::Current => {}
        Fence::Unreconciled => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "settle-failed hold waits for ownership to reconcile"
            );
            return Ok(None);
        }
        Fence::Superseded => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "turn moved on before its settle-failed hold; usage kept, tail discarded"
            );
            record_usage_in_tx(tx, agent_id, &hold.usage)?;
            clear_attempt_in_tx(tx, agent_id, |active| is_attempt(active, attempt));
            return Ok(Some(Settled::Dropped));
        }
    }
    let since_ms = tx.now.timestamp_millis();
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Ok(Some(Settled::Dropped));
    };
    let recorded = meta
        .active_attempt
        .clone()
        .filter(|active| active.intent_key == attempt.intent_key);
    // Before L4a records active attempts the ledger's own identity is all that is known.
    let attempt = recorded.unwrap_or_else(|| ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 0,
        session_bind_token: String::new(),
        pin_generation,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    });
    let (truncated_bytes, truncated_rows) = (hold.truncated.bytes, hold.truncated.rows);
    tracing::error!(
        agent_id,
        ?attempt,
        truncated_bytes,
        truncated_rows,
        "settle refused; holding the agent with its unwritten usage and tail"
    );
    meta.agent_hold_id = super::session_store::mint_hold_id(meta);
    meta.hold = Some(AgentHold {
        reason: HoldReason::SettleFailed {
            attempt,
            usage: hold.usage.clone(),
            truncated_bytes,
            truncated_rows,
        },
        since_ms,
    });
    Ok(Some(Settled::Held))
}

/// Feeds runtime terminal events and attempt-keyed usage to the [`TurnLedger`].
pub struct SettlementBridge {
    ledger: Arc<TurnLedger>,
}

impl SettlementBridge {
    pub fn new(ledger: Arc<TurnLedger>) -> Self {
        Self { ledger }
    }
}

impl TurnObserver for SettlementBridge {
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

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        self.ledger.record_usage(agent_id, attempt, sample);
        Box::pin(async {})
    }

    fn on_thread_watermark<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        account_key: &'a str,
        thread_id: &'a str,
        total: u64,
    ) -> Io<'a, ()> {
        let watermark = Watermark {
            account_key: account_key.to_owned(),
            thread_id: thread_id.to_owned(),
            total,
        };
        self.ledger.record_watermark(agent_id, attempt, watermark);
        Box::pin(async {})
    }

    fn thread_watermark<'a>(&'a self, account_key: &'a str, thread_id: &'a str) -> Io<'a, u64> {
        let total = self.ledger.committed_watermark(account_key, thread_id);
        Box::pin(async move { total })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.ledger.settled(agent_id, attempt, outcome);
        Box::pin(async {})
    }

    fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
        Box::pin(self.ledger.flush_durably())
    }
}

/// Forwards every turn event to each observer in order.
pub struct FanOut(pub Vec<Arc<dyn TurnObserver>>);

impl TurnObserver for FanOut {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_usage(agent_id, sample.clone()).await;
            }
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        agent_id: &'a str,
        path: &'a str,
        changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_file_edit(agent_id, path, changed_loc).await;
            }
        })
    }

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_command(agent_id, sample.clone()).await;
            }
        })
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_attempt_usage(agent_id, attempt, sample.clone())
                    .await;
            }
        })
    }

    fn on_thread_watermark<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        account_key: &'a str,
        thread_id: &'a str,
        total: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_thread_watermark(agent_id, attempt, account_key, thread_id, total)
                    .await;
            }
        })
    }

    fn thread_watermark<'a>(&'a self, account_key: &'a str, thread_id: &'a str) -> Io<'a, u64> {
        Box::pin(async move {
            let mut total = 0;
            for observer in &self.0 {
                total = total.max(observer.thread_watermark(account_key, thread_id).await);
            }
            total
        })
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_provider_error(agent_id, attempt, signal.clone())
                    .await;
            }
        })
    }

    fn on_quota_telemetry<'a>(
        &'a self,
        account_key: &'a str,
        windows: Vec<QuotaWindowSample>,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_quota_telemetry(account_key, windows.clone())
                    .await;
            }
        })
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_text(agent_id, attempt, delta).await;
            }
        })
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_tool_call(agent_id, attempt, call.clone()).await;
            }
        })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_turn_settled(agent_id, attempt, outcome.clone())
                    .await;
            }
        })
    }

    fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
        Box::pin(async move {
            let mut all_flushed = true;
            for observer in &self.0 {
                if !observer.flush_durably().await {
                    all_flushed = false;
                }
            }
            all_flushed
        })
    }
}

#[cfg(test)]
mod reexpect_tests;
#[cfg(test)]
mod tests {
    use super::*;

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
            tickets: Vec::new(),
            strikes: 0,
            phase: Phase::Normal,
            hold_failures: 0,
            truncated: None,
            model_verified: false,
        }
    }

    fn tool() -> Output {
        Output::Tool {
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
        let worst = (TICK_BYTES - TOOL_COST + 1) * DRAIN_TICKS;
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

    mod strict {
        use super::*;
        use crate::daemon::DaemonConfig;
        use crate::fixture::ids;
        use crate::mcp::advisories::CallUsage;

        const AGENT: &str = ids::AGENT_MAP_VIEW;

        struct Rig {
            dir: std::path::PathBuf,
            daemon: Arc<AkortDaemon>,
            ledger: TurnLedger,
            model: String,
        }

        impl Drop for Rig {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        async fn rig(name: &str) -> (Rig, TurnAttempt) {
            let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
            let daemon = AkortDaemon::open(
                DaemonConfig::new(&dir)
                    .with_clock(Arc::new(crate::clock::ManualClock::new(
                        crate::fixture::at(10, 50),
                    )))
                    .with_atlas_seed(),
            )
            .expect("open seeded daemon");
            let gov = daemon
                .host(|tx| {
                    let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
                    meta.turn_id = "turn-strict".to_owned();
                    meta.turn_generation = 1;
                    meta.turn_settled = false;
                    let mut row = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                    row.state = Some(v1::AgentState::Running as i32);
                    tx.put(row);
                    let pin = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
                    let route = pin.route.clone().expect("route");
                    Ok(DispatchedGovernance {
                        policy: EffectivePolicy::default_for(&route.model_key),
                        mission_id: crate::mission::mission_of_agent(tx.state(), AGENT)
                            .unwrap_or_default(),
                        agent_id: AGENT.to_owned(),
                        plan_node_id: None,
                        role: "reviewer".into(),
                        adapter_key: route.harness_key.clone(),
                        route,
                        account_id: pin.account_key,
                        endpoint_fingerprint: None,
                        chain_entry: ChainEntry::Standard,
                    })
                })
                .await
                .expect("host")
                .expect("running");
            let attempt = TurnAttempt {
                intent_key: format!("intent-{name}"),
                turn_id: "turn-strict".into(),
                turn_generation: 1,
            };
            let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
            let ledger = TurnLedger::manual(daemon.clone());
            ledger.expect(AGENT, &attempt, pin);
            let model = gov.route.model_key.clone();
            ledger.record_dispatched_governance(&attempt.intent_key, gov);
            ledger.started(&attempt.intent_key).await;
            (
                Rig {
                    dir,
                    daemon,
                    ledger,
                    model,
                },
                attempt,
            )
        }

        impl Rig {
            fn rows(&self, attempt: &TurnAttempt) -> Vec<v1::TranscriptItem> {
                let thread = self
                    .daemon
                    .read(|s| s.tables.agents[AGENT].thread_id.clone());
                let mut rows = self.daemon.transcript_rows(&thread).expect("rows");
                rows.retain(|item| item.turn_id == attempt.turn_id);
                rows
            }

            fn text(&self, attempt: &TurnAttempt) -> String {
                self.rows(attempt)
                    .into_iter()
                    .filter_map(|item| match item.body {
                        Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                        _ => None,
                    })
                    .collect()
            }

            fn report(&self, attempt: &TurnAttempt, model: &str) {
                self.ledger.record_usage(
                    AGENT,
                    attempt,
                    UsageSample {
                        call: Some(CallUsage {
                            call_key: "call-1".into(),
                            model_key: model.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
            }

            fn finish(&self, attempt: &TurnAttempt) -> SettleTicket {
                self.ledger.settled(AGENT, attempt, TurnOutcome::Completed);
                self.ledger.ticket(&attempt.intent_key).expect("tracked")
            }

            fn state(&self) -> Option<v1::AgentState> {
                self.daemon.read(|s| {
                    s.get::<v1::Agent>(AGENT)
                        .and_then(|agent| agent.state)
                        .and_then(|raw| v1::AgentState::try_from(raw).ok())
                })
            }

            async fn guardrails(&self) -> i64 {
                self.daemon
                    .query_ledger(|conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'executed_model_mismatch'",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(Into::into)
                    })
                    .await
                    .expect("guardrail count")
            }

            /// Ticks until the attempt settles, returning every report.
            async fn drain(&self, ticket: &mut SettleTicket) -> Vec<TickReport> {
                let mut reports = Vec::new();
                for _ in 0..DRAIN_TICKS * 4 {
                    reports.push(self.ledger.tick().await);
                    if !reports.last().expect("report").terminals.is_empty() {
                        break;
                    }
                }
                assert!(
                    ticket.try_settled().is_some()
                        || !reports.last().expect("report").terminals.is_empty()
                );
                reports
            }
        }

        fn big_text(bytes: usize) -> String {
            (0..bytes)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect()
        }

        #[tokio::test]
        async fn f559_a_strict_turn_publishes_nothing_mid_turn_and_nothing_on_mismatch() {
            let (rig, attempt) = rig("strict-mid-turn").await;
            rig.ledger
                .push_output(AGENT, &attempt, Output::Text("untrusted".into()))
                .await;
            rig.ledger.push_output(AGENT, &attempt, tool()).await;
            let mid = rig.ledger.tick().await;
            assert_eq!(mid.transactions, 0, "a held strict turn plans nothing");
            assert!(rig.rows(&attempt).is_empty());
            rig.report(&attempt, "substituted-model");
            let mut ticket = rig.finish(&attempt);
            let done = rig.ledger.tick().await;
            assert_eq!(
                done.terminals,
                vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
            );
            assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
            assert!(rig.rows(&attempt).is_empty(), "zero rows ever committed");
            assert_eq!(rig.guardrails().await, 1);
            assert_eq!(rig.state(), Some(v1::AgentState::Failed));
        }

        #[tokio::test]
        async fn f559_a_multi_slice_mismatch_is_blocked_on_the_first_slice() {
            let (rig, attempt) = rig("strict-multi-mismatch").await;
            rig.ledger
                .push_output(AGENT, &attempt, Output::Text(big_text(3 * TICK_BYTES)))
                .await;
            for _ in 0..3 {
                rig.ledger.push_output(AGENT, &attempt, tool()).await;
            }
            rig.report(&attempt, "substituted-model");
            let mut ticket = rig.finish(&attempt);
            let first = rig.ledger.tick().await;
            assert_eq!(
                first.terminals,
                vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
            );
            assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
            assert!(
                !rig.ledger.tracks(&attempt.intent_key),
                "no follow-up slice remains"
            );
            assert_eq!(rig.ledger.tick().await.transactions, 0);
            assert!(rig.rows(&attempt).is_empty());
            assert_eq!(rig.state(), Some(v1::AgentState::Failed));
        }

        #[tokio::test]
        async fn f559_a_verified_multi_slice_turn_commits_every_slice_in_order() {
            let (rig, attempt) = rig("strict-multi-match").await;
            let text = big_text(3 * TICK_BYTES + 17);
            rig.ledger
                .push_output(AGENT, &attempt, Output::Text(text.clone()))
                .await;
            rig.report(&attempt, &rig.model.clone());
            let mut ticket = rig.finish(&attempt);
            let reports = rig.drain(&mut ticket).await;
            assert!(reports.len() > 1, "the output spans several slices");
            assert_eq!(
                reports.last().expect("report").terminals,
                vec![(attempt.intent_key.clone(), Settled::Settled)]
            );
            assert_eq!(rig.text(&attempt), text, "every slice commits, in order");
            assert_eq!(rig.guardrails().await, 0);
        }

        #[tokio::test]
        async fn f559_a_held_strict_turn_past_the_attempt_cap_never_blocks_its_producer() {
            for matches in [false, true] {
                let (rig, attempt) = rig(&format!("strict-overflow-{matches}")).await;
                let pushed = tokio::time::timeout(
                    Duration::from_secs(30),
                    rig.ledger.push_output(
                        AGENT,
                        &attempt,
                        Output::Text(big_text(ATTEMPT_CAP + TICK_BYTES)),
                    ),
                )
                .await;
                assert!(
                    pushed.is_ok(),
                    "push_output must not wait on a held strict turn"
                );
                rig.ledger.push_output(AGENT, &attempt, tool()).await;
                let model = if matches {
                    rig.model.clone()
                } else {
                    "substituted-model".into()
                };
                rig.report(&attempt, &model);
                let mut ticket = rig.finish(&attempt);
                let reports = rig.drain(&mut ticket).await;
                let settled = reports.last().expect("report").terminals.clone();
                if matches {
                    assert_eq!(
                        settled,
                        vec![(attempt.intent_key.clone(), Settled::Settled)]
                    );
                    assert_eq!(
                        rig.text(&attempt).len(),
                        ATTEMPT_CAP,
                        "the buffered prefix drains; the tail is only counted"
                    );
                } else {
                    assert_eq!(
                        settled,
                        vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
                    );
                    assert!(rig.rows(&attempt).is_empty());
                }
            }
        }

        /// The model check fails a strict turn that failed without a word, as it did before failures left a marker.
        #[tokio::test]
        async fn a_strict_turn_that_fails_silently_is_still_blocked_and_says_so() {
            let not_run = NotRun::SessionOver("claude");
            for (name, outcome, expected) in [
                (
                    "strict-failed",
                    TurnOutcome::Failed("API Error: bad key sk-secret".into()),
                    "Not answered: codex failed before it answered".to_owned(),
                ),
                (
                    "strict-not-run",
                    TurnOutcome::NotRun(not_run.clone()),
                    format!("Not answered: {not_run}"),
                ),
            ] {
                let (rig, attempt) = rig(name).await;
                rig.ledger.settled(AGENT, &attempt, outcome);
                let mut ticket = rig.ledger.ticket(&attempt.intent_key).expect("tracked");
                let reports = rig.drain(&mut ticket).await;
                assert_eq!(
                    reports.last().expect("report").terminals,
                    vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
                );
                assert_eq!(rig.guardrails().await, 1);
                assert_eq!(rig.state(), Some(v1::AgentState::Failed));
                let labels: Vec<_> = rig
                    .rows(&attempt)
                    .into_iter()
                    .filter_map(|item| match item.body {
                        Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                        _ => None,
                    })
                    .collect();
                assert_eq!(labels, [expected]);
            }
        }

        /// A strict turn that streamed output, then closed on an outage after reporting `model` (or nothing).
        async fn outage_after(
            name: &str,
            model: Option<&str>,
        ) -> (
            Rig,
            TurnAttempt,
            Settled,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let (rig, attempt) = rig(name).await;
            let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = closes.clone();
            rig.ledger.set_outage_terminal(Arc::new(move |_, _| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }));
            rig.ledger
                .push_output(AGENT, &attempt, Output::Text("partial".into()))
                .await;
            rig.ledger.push_output(AGENT, &attempt, tool()).await;
            if let Some(model) = model {
                rig.report(&attempt, model);
            }
            rig.ledger.record_provider_signal(
                AGENT,
                &attempt,
                ProviderSignal {
                    network_failure: true,
                    ..Default::default()
                },
            );
            let mut ticket = rig.finish(&attempt);
            let reports = rig.drain(&mut ticket).await;
            let terminals = reports.last().expect("report").terminals.clone();
            assert_eq!(terminals.len(), 1);
            assert!(!rig.ledger.tracks(&attempt.intent_key), "no buffer remains");
            let settled = terminals[0].1;
            (rig, attempt, settled, closes)
        }

        #[tokio::test]
        async fn f564_an_outage_never_hides_a_strict_model_substitution() {
            let (rig, attempt, settled, closes) =
                outage_after("strict-outage-mismatch", Some("substituted-model")).await;
            assert_eq!(settled, Settled::MismatchBlocked);
            assert!(rig.rows(&attempt).is_empty(), "zero rows ever committed");
            assert_eq!(rig.guardrails().await, 1);
            assert_eq!(rig.state(), Some(v1::AgentState::Failed));
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn f564_a_strict_outage_without_model_evidence_closes_unwritten() {
            let (rig, attempt, settled, closes) = outage_after("strict-outage-missing", None).await;
            assert_eq!(settled, Settled::OutageClosed);
            assert!(
                rig.rows(&attempt).is_empty(),
                "unverified output never published"
            );
            assert_eq!(rig.guardrails().await, 0);
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn f564_a_verified_strict_outage_writes_its_output_and_closes() {
            let model = rig("strict-outage-model").await.0.model.clone();
            let (rig, attempt, settled, closes) =
                outage_after("strict-outage-match", Some(&model)).await;
            assert_eq!(settled, Settled::OutageClosed);
            assert_eq!(rig.text(&attempt), "partial");
            assert_eq!(rig.rows(&attempt).len(), 2, "the text and tool rows commit");
            assert_eq!(rig.guardrails().await, 0);
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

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
        ledger2.push_output("a1", &attempt, tool()).await;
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

            fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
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
        // Unstarted entry must NOT cause flush_durably to spin.
        ledger.expect("a1", &unstarted, 1);
        ledger
            .push_output("a1", &unstarted, Output::Text("held".into()))
            .await;

        let count1 = Arc::new(AtomicUsize::new(0));
        let count2 = Arc::new(AtomicUsize::new(0));
        let fanout = FanOut(vec![
            Arc::new(CountingObserver(count1.clone())),
            Arc::new(SettlementBridge::new(ledger.clone())),
            Arc::new(CountingObserver(count2.clone())),
        ]);
        assert!(fanout.flush_durably().await);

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

            fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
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
            !fanout.flush_durably().await,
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
}
