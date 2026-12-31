use akort_proto::v1;
use akort_proto::v1::{AccountHealth, AccountLifecycleStatus as Status, AgentState, ErrorClass};
use akort_provider_types::descriptor::rejects_credential;
use akort_provider_types::launch::TurnAttempt;

use super::accounts::{aimd_halve, source_enabled};
use super::credential::credential_rejected;
use super::overlay::{clear_overlay, set_overlay};
use super::provider_report::report_green;
use super::rollover::{account_name, current_account_name, fail_over, wake_interrupted};
use super::turn_boundary::turn_end_fence;
use crate::capacity::now_ms;
use crate::clock::ts;
use crate::error::{Rejection, invalid, not_found};
use crate::harness::ProviderSignal;
use crate::harness::session_store::OutboxClaim;
use crate::mission::{bump, mission_of_agent, refresh_mission, set_agent_state};
use crate::state::{DaemonState, account_health, account_status, agent_state};
use crate::storage::Tx;
use crate::turns::OutageClose;

/// A rate-limit hold without a provider `Retry-After` waits this long before its timer proves recovery.
pub const RATE_LIMIT_HOLD_MS: i64 = 60_000;

pub(super) fn mark_outage_since(tx: &mut Tx, account_key: &str, now: i64) -> i64 {
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    *meta.outage_since_ms.get_or_insert(now)
}

pub(super) fn throttle_account(tx: &mut Tx, account_key: &str, retry_after_until_ms: Option<i64>) {
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    aimd_halve(meta);
    meta.retry_after_until_ms = retry_after_until_ms;
}

pub(super) fn cool_account(tx: &mut Tx, account_key: &str, resets_at: prost_types::Timestamp) {
    if let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() {
        if account_status(&account) == Some(Status::AccountStatusActive) {
            account.status = Some(Status::AccountStatusCooldown as i32);
        }
        account.resets_at = Some(resets_at);
        bump(&mut account.r#ref);
        tx.put(account);
    }
}

fn mark_unhealthy(tx: &mut Tx, account_key: &str) {
    if let Some(mut account) = tx.get::<v1::Account>(account_key).cloned()
        && account_health(&account) != Some(AccountHealth::Unhealthy)
    {
        account.health = Some(AccountHealth::Unhealthy as i32);
        account.measured_at = Some(ts(tx.now));
        bump(&mut account.r#ref);
        tx.put(account);
    }
}

/// A provider-supplied wait as a checked, representable instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAt {
    Absent,
    At(chrono::DateTime<chrono::Utc>),
    /// Unrepresentable as an instant; it counts as no evidence.
    OutOfRange,
}

impl RetryAt {
    pub fn at_ms(self) -> Option<i64> {
        match self {
            Self::At(at) => Some(at.timestamp_millis()),
            Self::Absent | Self::OutOfRange => None,
        }
    }
}

/// The one deadline every hold, overlay and AIMD write derives from `retry_after_ms`; never unchecked arithmetic.
pub fn retry_at(now: chrono::DateTime<chrono::Utc>, retry_after_ms: Option<u64>) -> RetryAt {
    let Some(ms) = retry_after_ms else {
        return RetryAt::Absent;
    };
    i64::try_from(ms)
        .ok()
        .and_then(chrono::Duration::try_milliseconds)
        .and_then(|wait| now.checked_add_signed(wait))
        .map_or(RetryAt::OutOfRange, RetryAt::At)
}

/// What proves an outage hold over: reachability for the network classes, the persisted timer for the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProofClass {
    Network,
    Timer,
}

impl ProofClass {
    /// `None` for classes that never take an outage hold.
    pub fn of(class: ErrorClass) -> Option<Self> {
        match class {
            ErrorClass::TransientNetwork | ErrorClass::ProviderOutage => Some(Self::Network),
            ErrorClass::MicroRateLimit | ErrorClass::MacroQuotaExhausted => Some(Self::Timer),
            ErrorClass::SessionLost | ErrorClass::FatalConfig => None,
        }
    }
}

/// One agent's durable outage hold with the evidence recorded when it was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutageHold {
    pub agent_id: String,
    pub account: String,
    pub class: ErrorClass,
    pub proof: ProofClass,
    /// The latest persisted timer; the hold is never released before it.
    pub deadline_ms: Option<i64>,
    pub since_ms: i64,
}

impl OutageHold {
    /// A timer-class hold without a recorded deadline never elapses; only an Owner resume releases it.
    pub fn elapsed(&self, now_ms: i64) -> bool {
        match (self.proof, self.deadline_ms) {
            (_, Some(deadline)) => deadline <= now_ms,
            (ProofClass::Timer, None) => false,
            (ProofClass::Network, None) => true,
        }
    }
}

/// Every durable outage hold, read from `AgentMeta` and never from overlays; a hold of an unknown class is not listed and stays held.
pub fn outage_holds(state: &DaemonState) -> Vec<OutageHold> {
    state
        .internal
        .agents
        .iter()
        .filter_map(|(agent_id, meta)| {
            let hold = meta.hold.as_ref()?;
            let crate::state::HoldReason::Outage {
                account,
                class,
                retry_after_until_ms,
                resets_at,
            } = &hold.reason
            else {
                return None;
            };
            let class = ErrorClass::try_from(*class).ok()?;
            Some(OutageHold {
                agent_id: agent_id.clone(),
                account: account.clone(),
                class,
                proof: ProofClass::of(class)?,
                deadline_ms: (*retry_after_until_ms).max(*resets_at),
                since_ms: hold.since_ms,
            })
        })
        .collect()
}

pub fn account_probe_epoch(state: &DaemonState, account_key: &str) -> u64 {
    state
        .internal
        .accounts
        .get(account_key)
        .map_or(0, |meta| meta.probe_epoch)
}

/// A hold recovery may release: neither Stopped nor stopping, nor in a paused mission.
fn hold_resumable(tx: &Tx, agent_id: &str) -> bool {
    crate::mission::waves::wake_deliverable(tx, agent_id)
}

/// A resumable network-class hold on the account that no reachability proof has released yet.
pub(super) fn network_hold_remains(tx: &Tx, account_key: &str) -> bool {
    outage_holds(tx.state()).iter().any(|hold| {
        hold.account == account_key
            && hold.proof == ProofClass::Network
            && hold_resumable(tx, &hold.agent_id)
    })
}

/// The outage close the turn ledger runs instead of the normal settle once a provider signal was recorded:
/// the turn ends without its pending route or failback, and the agent moves on or waits under a durable hold.
#[doc(hidden)]
pub fn outage_terminal_in_tx(tx: &mut Tx, close: &OutageClose) -> Result<(), Rejection> {
    if rejects_credential(close.signal) {
        return credential_rejected(tx, close, None).map(drop);
    }
    let class = crate::harness::classify(close.signal);
    ProofClass::of(class).ok_or_else(invalid)?;
    let account = open_turn_account(tx, close)?;
    record_evidence(tx, &account, class, close.signal);
    close_turn(tx, close)?;
    let interrupted = Some(close.attempt);
    hold_for_outage_in_tx(
        tx,
        close.agent_id,
        account,
        class,
        close.signal,
        interrupted,
    )
}

/// The account of the open turn `close` names; refused when its turn or pin has moved.
pub(super) fn open_turn_account(tx: &Tx, close: &OutageClose) -> Result<String, Rejection> {
    let (_, pin) = turn_end_fence(
        tx,
        close.agent_id,
        &close.attempt.turn_id,
        close.attempt.turn_generation,
        close.pin_generation,
    )?;
    pin.map(|pin| pin.account_key).ok_or_else(not_found)
}

/// Ends an accepted turn. Call it after the account's evidence is recorded: it retries whoever waits for that account.
pub(super) fn close_turn(tx: &mut Tx, close: &OutageClose) -> Result<(), Rejection> {
    let agent_id = close.agent_id;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.turn_settled = true;
    }
    crate::turns::clear_attempt_in_tx(tx, agent_id, |active| {
        active.intent_key == close.attempt.intent_key
    });
    if tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent_state(agent) == Some(AgentState::Running))
    {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
    }
    Ok(())
}

/// A refusal before acceptance, fenced on pin, claim and reservation. In one tx the exact claim is requeued, the
/// evidence recorded, the reservation released, and the agent moved with its Send or held; `false` (nothing written)
/// when a fence moved.
#[doc(hidden)]
pub fn outage_rejected_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    claim: &OutboxClaim,
    attempt: &TurnAttempt,
    pin_generation: u64,
    signal: &ProviderSignal,
) -> Result<bool, Rejection> {
    let refused = OutageClose {
        agent_id,
        attempt,
        pin_generation,
        signal,
    };
    if rejects_credential(signal) {
        return credential_rejected(tx, &refused, Some(claim));
    }
    let class = crate::harness::classify(signal);
    if ProofClass::of(class).is_none() {
        return Ok(false);
    }
    let Some(account) = requeue_refused(tx, &refused, claim)? else {
        return Ok(false);
    };
    record_evidence(tx, &account, class, signal);
    release_reservation(tx, &refused);
    hold_for_outage_in_tx(tx, agent_id, account, class, signal, None)?;
    Ok(true)
}

fn is_reservation(active: &crate::state::ActiveAttempt, attempt: &TurnAttempt) -> bool {
    active.intent_key == attempt.intent_key
        && active.turn_id == attempt.turn_id
        && active.turn_generation == attempt.turn_generation
        && active.phase == crate::state::AttemptPhase::Reserved
}

/// Returns the exact claim to pending, so no restart can close it as unknown, and names the account that refused it;
/// `None`, with nothing written, when the pin, the reservation or the claim has moved.
pub(super) fn requeue_refused(
    tx: &mut Tx,
    refused: &OutageClose,
    claim: &OutboxClaim,
) -> Result<Option<String>, Rejection> {
    let pin = tx.get::<v1::Pin>(refused.agent_id);
    let Some(account) = pin
        .filter(|pin| pin.generation == refused.pin_generation)
        .map(|pin| pin.account_key.clone())
    else {
        return Ok(None);
    };
    let holds_reservation = tx
        .internal_ref()
        .agents
        .get(refused.agent_id)
        .and_then(|meta| meta.active_attempt.as_ref())
        .is_some_and(|active| is_reservation(active, refused.attempt));
    if !holds_reservation
        || !crate::mission::requeue_claim(tx, &claim.intent_key, claim.claim_generation)?
    {
        return Ok(None);
    }
    Ok(Some(account))
}

/// Call it after the account's evidence is recorded: it retries whoever waits for that account.
pub(super) fn release_reservation(tx: &mut Tx, refused: &OutageClose) {
    crate::turns::clear_attempt_in_tx(tx, refused.agent_id, |active| {
        is_reservation(active, refused.attempt)
    });
}

/// A rejected quota window is fully used until it resets.
fn record_exhausted_window(tx: &mut Tx, account: &str, signal: &ProviderSignal) {
    use crate::harness::QuotaWindowKind;
    let window_key = match signal.quota_window {
        Some(QuotaWindowKind::FiveHour) => "five_hour",
        Some(QuotaWindowKind::Weekly) => "seven_day",
        Some(QuotaWindowKind::Burst) | None => return,
    };
    let sample = akort_daemon_kernel::session::QuotaWindowSample {
        window_key: window_key.to_owned(),
        used_fraction: 1.0,
        resets_at: signal.resets_at,
        measured_at: tx.now,
    };
    crate::routing::accounts::record_quota_windows_in_tx(tx, account, &[sample]);
}

/// What the signal says about the account itself.
fn record_evidence(tx: &mut Tx, account: &str, class: ErrorClass, signal: &ProviderSignal) {
    match class {
        ErrorClass::TransientNetwork => mark_unhealthy(tx, account),
        ErrorClass::ProviderOutage => {
            mark_unhealthy(tx, account);
            let now = now_ms(tx);
            mark_outage_since(tx, account, now);
        }
        ErrorClass::MicroRateLimit => {
            let retry = retry_at(tx.now, signal.retry_after_ms);
            throttle_account(tx, account, retry.at_ms());
        }
        ErrorClass::MacroQuotaExhausted => {
            if let Some(at) = signal.resets_at {
                cool_account(tx, account, ts(at));
            }
            record_exhausted_window(tx, account, signal);
        }
        ErrorClass::SessionLost | ErrorClass::FatalConfig => {}
    }
}

/// Records the durable hold with its deadline, the overlay, and a new probe epoch. A quota-exhausted pinned agent with
/// a known reset moves to another source at once when one admits it. `interrupted` is the accepted turn that was cut
/// off: nothing else would continue it, so it gets one wake. A refused Send is still pending and gets none.
fn hold_for_outage_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    account: String,
    class: ErrorClass,
    signal: &ProviderSignal,
    interrupted: Option<&TurnAttempt>,
) -> Result<(), Rejection> {
    let now = now_ms(tx);
    let retry = retry_at(tx.now, signal.retry_after_ms);
    let retry_after = retry.at_ms();
    let resets_at = signal.resets_at.map(|at| at.timestamp_millis());
    if class == ErrorClass::MacroQuotaExhausted
        && resets_at.is_some()
        && tx.get::<v1::Pin>(agent_id).is_some()
        && fail_over(tx, agent_id, &account, class, "macro_quota_failover")?
    {
        if let Some(attempt) = interrupted {
            let why = format!(
                "Your previous turn was interrupted: account `{}` has no quota left. You now run on account `{}`.",
                account_name(tx, &account),
                current_account_name(tx, agent_id),
            );
            let key = format!("rollover-resumed:{}", attempt.intent_key);
            wake_interrupted(tx, agent_id, &key, &why)?;
        }
        return Ok(());
    }
    let retry_after_until_ms = match class {
        // Out-of-range evidence is no evidence: a timer hold without a deadline waits for the Owner.
        ErrorClass::MicroRateLimit if retry == RetryAt::Absent => Some(now + RATE_LIMIT_HOLD_MS),
        _ => retry_after,
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && !matches!(
            meta.hold.as_ref().map(|hold| &hold.reason),
            Some(crate::state::HoldReason::SettleFailed { .. })
        )
    {
        meta.agent_hold_id = crate::harness::session_store::mint_hold_id(meta);
        meta.hold = Some(crate::state::AgentHold {
            reason: crate::state::HoldReason::Outage {
                account: account.clone(),
                class: class as i32,
                retry_after_until_ms,
                resets_at,
            },
            since_ms: now,
        });
    }
    set_overlay(tx, agent_id, &crate::harness::provider_error(signal, None));
    tx.internal()
        .accounts
        .entry(account)
        .or_default()
        .probe_epoch += 1;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// What one recovery proof did for an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// A hold was recorded after the proof's epoch was read, or the account's source is missing or off; nothing changed.
    Stale,
    Applied {
        resumed: Vec<String>,
        /// No resumable network-class hold remains, so the account is healthy again.
        green: bool,
    },
}

/// Releases every resumable hold on `account_key` that `proof` covers and whose persisted deadline passed,
/// each with one resume wake; `epoch` must still be the account's durable probe epoch.
#[doc(hidden)]
pub fn recover_account_in_tx(
    tx: &mut Tx,
    account_key: &str,
    proof: ProofClass,
    epoch: u64,
) -> Result<Recovery, Rejection> {
    if account_probe_epoch(tx.state(), account_key) != epoch {
        return Ok(Recovery::Stale);
    }
    if source_enabled(tx, account_key)? != Some(true) {
        return Ok(Recovery::Stale);
    }
    let now = now_ms(tx);
    let proven: Vec<OutageHold> = outage_holds(tx.state())
        .into_iter()
        .filter(|hold| hold.account == account_key && hold.proof == proof && hold.elapsed(now))
        .collect();
    let mut resumed = Vec::new();
    for hold in proven {
        if !hold_resumable(tx, &hold.agent_id) {
            continue;
        }
        if let Some(meta) = tx.internal().agents.get_mut(&hold.agent_id) {
            meta.hold = None;
        }
        clear_overlay(tx, &hold.agent_id);
        crate::mission::waves::enqueue_system_wake(
            tx,
            &hold.agent_id,
            &format!("outage-resumed:{}", hold.since_ms),
            outage_resume_text(&hold, proof, tx.now),
            None,
        )?;
        if let Some(mission_id) = mission_of_agent(tx.state(), &hold.agent_id) {
            refresh_mission(tx, &mission_id);
        }
        resumed.push(hold.agent_id);
    }
    if tx.get::<v1::Account>(account_key).is_some() {
        report_green(tx, account_key)?;
    }
    Ok(Recovery::Applied {
        resumed,
        green: !network_hold_remains(tx, account_key),
    })
}

/// A failed or unsupported reachability probe re-arms each network hold's backoff and records `reason_code`; `false` when
/// stale as in [`Recovery::Stale`].
#[doc(hidden)]
pub fn probe_failed_in_tx(
    tx: &mut Tx,
    account_key: &str,
    epoch: u64,
    reason_code: &str,
) -> Result<bool, Rejection> {
    if account_probe_epoch(tx.state(), account_key) != epoch
        || source_enabled(tx, account_key)? != Some(true)
    {
        return Ok(false);
    }
    for hold in outage_holds(tx.state()) {
        if hold.account == account_key && hold.proof == ProofClass::Network {
            let error = v1::ProviderError {
                class: Some(hold.class as i32),
                reason_code: reason_code.to_owned(),
                ..Default::default()
            };
            set_overlay(tx, &hold.agent_id, &error);
        }
    }
    Ok(true)
}

/// The model-facing resume wake: only recorded facts, well under 4,000 bytes.
pub fn outage_resume_text(
    hold: &OutageHold,
    proof: ProofClass,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let since = chrono::DateTime::from_timestamp_millis(hold.since_ms)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default();
    let proof = match proof {
        ProofClass::Network => "the provider endpoint answered a reachability probe",
        ProofClass::Timer => "the recorded retry deadline elapsed",
    };
    let account: String = hold.account.chars().take(128).collect();
    format!(
        "[system] Your previous turn was interrupted by {class} on account `{account}` at {since}. \
         It has recovered: {proof} at {now}. The interrupted turn's output may be incomplete. \
         Continue the task from the last step the transcript shows as completed; do not repeat actions that already succeeded.",
        class = hold.class.as_str_name(),
        now = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}
