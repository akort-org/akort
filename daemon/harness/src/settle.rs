//! The one bounded writer for turn output and settlement: one host tx per tick, each attempt in its own savepoint so a failure is only its own.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::ProviderSignal;
use super::pool::{Ended, NotRun, TurnAttempt, TurnOutcome};
use super::transcript::{Cursor, Output, RowWrites, SEGMENT_BYTES, write_in_tx};
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection};
use crate::mcp::advisories::UsageSample;
use crate::permissions;
use crate::routing::governance::{
    self, ApprovalRequester, ChainEntry, DispatchKind, EffectivePolicy, GovernanceInput,
};
use crate::storage::Tx;
pub use crate::turns::OutageClose;
pub(crate) use crate::turns::{accept_attempt_in_tx, clear_attempt_in_tx, record_usage_in_tx};

mod boundary;
mod bridge;
mod dispatched;
mod ledger;
pub(crate) mod tool_results;

pub use boundary::Watermark;
use boundary::{
    Fence, account_in_tx, executed_model_blocked, fence, hold_in_tx, mark_unanswered,
    reported_models, settle_in_tx,
};
pub use bridge::{FanOut, SettlementBridge};
use dispatched::TurnGovernance;
pub use ledger::TurnLedger;

/// One host tx per tick, committed or rolled back, recovery included.
pub const TICK: Duration = Duration::from_millis(250);
/// Budget one attempt may write per tick, in [`cost`] units: text and tool result bytes, at least [`TOOL_COST`] per tool row or result.
pub const TICK_BYTES: usize = 64 * 1024;
/// Tool rows and results per attempt per tick.
pub const TICK_TOOLS: usize = 16;
/// A tool row's share of the tick budget, so it caps rows as well as bytes.
pub const TOOL_COST: usize = TICK_BYTES / TICK_TOOLS;
/// The most one unsplittable unit costs: a tool result as `stored_output` cuts it.
pub const MAX_UNIT_COST: usize = 16 * 1024;
/// A healthy attempt settles within this many ticks of its terminal, plus one per unattributable whole-tx rollback, whatever its batchmates do.
pub const DRAIN_TICKS: usize = 16;
/// Producers of one attempt wait at this buffered cost; a tick that does not drain consumes more than `TICK_BYTES - MAX_UNIT_COST`.
pub const ATTEMPT_CAP: usize = DRAIN_TICKS * (TICK_BYTES - MAX_UNIT_COST);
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
        Output::ToolResult { output, .. } => TOOL_COST.max(output.len()),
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
    /// Became both started and ended since the last pass selected its work.
    just_ended: bool,
    tickets: Vec<oneshot::Sender<Settled>>,
    /// Consecutive committed ticks in which the attempt's own savepoint failed.
    strikes: u32,
    phase: Phase,
    hold_failures: u32,
    /// Set once poisoned, or once a held strict turn overflows its cap: what the dropped tail would have written.
    truncated: Option<Tally>,
    /// A strict turn's executed model passed verification; its held output may now be written.
    model_verified: bool,
    /// Text an earlier daemon already wrote of a turn that is replayed from its start; dropped as it arrives again.
    replayed: String,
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
    /// A strict executed-model mismatch, or a resumed turn nothing can verify: the guardrail of a mismatch is recorded, the turn is not settled and the agent is Failed.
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
    /// The login the turn was dispatched under; `None` for an account without a source row.
    pub(crate) credential_epoch: Option<u64>,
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
    /// Set when the turn failed and left nothing in the thread, or when Akort ended it.
    unanswered: Option<Unanswered>,
    /// The turn failed after the agent had written something, and nobody says why.
    cut_off: bool,
    completed: bool,
}

/// Why a failed turn left nothing, or why Akort ended it; the provider's own words stay in the log.
enum Unanswered {
    Ended(Ended),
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
            Output::Tool { key, summary, .. } => {
                self.bytes += (key.len() + summary.len()) as u64;
                self.rows += 1;
                self.room = 0;
            }
            // It would have rewritten its call's row, so it adds no row and closes no segment.
            Output::ToolResult { output, .. } => self.bytes += output.len() as u64,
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
    governance: Option<TurnGovernance>,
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

/// Which attempts a pass handles.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    All,
    /// Only those that just ended and have no failed write; `All` alone retries.
    Ended,
}

struct Inner {
    daemon: Arc<AkortDaemon>,
    entries: Mutex<Ledger>,
    space: Notify,
    /// Raised with [`Entry::just_ended`]; shared, so that the flusher waits on it without keeping the ledger alive.
    wake: Arc<Notify>,
    /// Serializes passes; true if the last one rolled back whole, which strikes no attempt but still leaves the retry to the tick.
    tick: tokio::sync::Mutex<bool>,
    outage: Mutex<Option<OutageTerminal>>,
}

#[derive(Default)]
struct Ledger {
    entries: HashMap<String, Entry>,
    total: usize,
    /// Admitted dispatch facts per intent; evicted when the attempt settles or is forgotten.
    governance: BTreeMap<String, TurnGovernance>,
    /// Agents whose output left memory without proof that it, or its loss, is stored; until a flush of theirs answers `true`.
    dropped: BTreeSet<String>,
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
            let whole = settled == Settled::Settled && entry.truncated.is_none();
            if !whole && settled != Settled::Held {
                self.dropped.insert(entry.agent_id.clone());
            }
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

/// The next slice of `entry`'s output within [`TICK_BYTES`]; text splits only on UTF-8 boundaries, tool rows and results never overrun.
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
    let wrote = entry.cursor.rows != 0 || !entry.pending.is_empty();
    Terminal {
        usage: entry.usage.clone(),
        watermark: entry.watermark.clone(),
        signal: entry.signal.clone(),
        completed: matches!(entry.terminal, Some(TurnOutcome::Completed)),
        cut_off: wrote && matches!(entry.terminal, Some(TurnOutcome::Failed(_))),
        unanswered: match &entry.terminal {
            Some(TurnOutcome::Ended(why)) => Some(Unanswered::Ended(why.clone())),
            Some(TurnOutcome::NotRun(why)) => Some(Unanswered::NotRun(why.clone())),
            _ if wrote => None,
            Some(TurnOutcome::Failed(_)) => Some(Unanswered::Failed {
                http_status: entry.signal.as_ref().and_then(|signal| signal.http_status),
            }),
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

/// Whether the next tick has anything to write for `entry`.
fn is_due(entry: &Entry, strict: bool) -> bool {
    let ready = entry.terminal.is_some();
    entry.started
        && match entry.phase {
            Phase::Normal => ready || !(strict || entry.pending.is_empty()),
            Phase::Poisoned => ready,
            Phase::Quarantined => false,
        }
}

/// What `entry` does this tick, if anything; the hold is planned only when one more own failure poisons it.
fn plan(key: &str, entry: &Entry, governance: Option<&TurnGovernance>) -> Option<Plan> {
    let strict = governance.is_some_and(TurnGovernance::is_strict);
    if !is_due(entry, strict) {
        return None;
    }
    let ready = entry.terminal.is_some();
    let (slice, hold) = match entry.phase {
        Phase::Poisoned | Phase::Quarantined => (None, Some(hold_plan(entry))),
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

/// A slice with what the attempt's end needs around it: its permission cards closed first, its calls ended last.
fn run_slice(
    tx: &mut Tx,
    plan: &Plan,
    slice: &Slice,
    outage: Option<&OutageTerminal>,
) -> Result<Outcome, DaemonError> {
    // Both are set only once the terminal event arrived, so no answer can reach the turn any more.
    if slice.verify.is_some() || slice.terminal.is_some() {
        permissions::close_open_in_tx(tx, &plan.agent_id, &plan.attempt)?;
    }
    let wrote = write_slice(tx, plan, slice, outage)?;
    if let Outcome::Wrote {
        settled: Some(_), ..
    } = &wrote
    {
        tool_results::end_in_tx(tx, &plan.attempt, plan.pin_generation);
    }
    Ok(wrote)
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
        let strict = gov.is_strict();
        match fence(tx, &plan.agent_id, &plan.attempt, plan.pin_generation)? {
            // F564: a provider that dropped before reporting a model leaves a strict turn unverifiable; the outage still closes it, unwritten.
            Fence::Current
                if strict
                    && evidence.signal.is_some()
                    && outage.is_some()
                    && !gov.is_lost()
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
                if executed_model_blocked(tx, &plan.agent_id, &plan.attempt, gov, evidence)? =>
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
        permissions::close_open_in_tx(tx, &plan.agent_id, &plan.attempt)?;
        let held = hold_in_tx(tx, &plan.agent_id, &plan.attempt, plan.pin_generation, hold)?;
        if held.is_some() {
            tool_results::end_in_tx(tx, &plan.attempt, plan.pin_generation);
        }
        Ok::<_, DaemonError>(held)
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
                    .savepoint(|tx| run_slice(tx, plan, slice, outage))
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
    fn mark_ended(&self, entry: &mut Entry) {
        entry.just_ended = true;
        self.wake.notify_one();
    }

    async fn pass(&self, scope: Scope) -> TickReport {
        let mut rolled_back = self.tick.lock().await;
        if *rolled_back && scope == Scope::Ended {
            return TickReport::default();
        }
        *rolled_back = false;
        let plans: Vec<Plan> = {
            let mut ledger = self.entries.lock();
            let Ledger {
                entries,
                governance,
                ..
            } = &mut *ledger;
            entries
                .iter_mut()
                .filter_map(|(key, entry)| {
                    let just_ended = std::mem::take(&mut entry.just_ended);
                    let selected = scope == Scope::All || (just_ended && entry.strikes == 0);
                    selected.then(|| plan(key, entry, governance.get(key)))?
                })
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
                *rolled_back = true;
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
                                ledger.dropped.insert(plan.agent_id.clone());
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

#[cfg(test)]
mod reexpect_tests;
#[cfg(test)]
mod tests;
