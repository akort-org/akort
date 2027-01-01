use std::collections::{HashMap, HashSet};

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus as Status, AgentState, IssueCode};

use crate::error::{Rejection, issue};
use crate::state::{AccountMeta, DaemonState, account_status, agent_state};
use crate::storage::Tx;
use akort_daemon_kernel::outbox::{OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND};

pub const DEFAULT_ACCOUNT_CAPACITY: u32 = 8;

/// Launches in flight by account, derived from the pins and the work that is live on them; nothing stores a count.
/// Reading costs one pass over all pins and one query over the open outbox rows, so take it once per decision.
#[derive(Debug, Default)]
pub struct InFlight(HashMap<String, u32>);

impl InFlight {
    /// `deciding` is left out: an agent never competes with its own launch for a route.
    pub fn read(tx: &Tx, deciding: &str) -> Result<Self, Rejection> {
        let kinds = [OUTBOX_KIND_SEND, OUTBOX_KIND_RESTART_AGENT];
        let undelivered: HashSet<String> = tx
            .sql
            .prepare_cached(
                "SELECT DISTINCT target_id FROM outbox
                 WHERE state IN ('pending', 'claimed') AND target_kind = 'agents' AND kind IN (?1, ?2)",
            )
            .and_then(|mut statement| statement.query_map(kinds, |row| row.get(0))?.collect())
            .map_err(|error| {
                tracing::error!(%error, "open launches unreadable");
                issue(IssueCode::Unsupported)
            })?;
        let mut open = HashMap::new();
        for (agent_id, pin) in tx.rows::<v1::Pin>() {
            if agent_id != deciding
                && (undelivered.contains(agent_id)
                    || turn_in_flight(tx.state(), agent_id)
                    || tx.has_staged_outbox_for(("agents", agent_id), &kinds))
            {
                *open.entry(pin.account_key.clone()).or_default() += 1;
            }
        }
        Ok(Self(open))
    }

    pub fn on(&self, account_key: &str) -> u32 {
        self.0.get(account_key).copied().unwrap_or(0)
    }
}

/// A turn the runtime holds, or one the agent is Running that has not reached it yet: a spawn, or a turn being restarted.
pub fn turn_in_flight(state: &DaemonState, agent_id: &str) -> bool {
    let running = state
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent_state(agent) == Some(AgentState::Running));
    state
        .internal
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.active_attempt.is_some() || running && !meta.turn_settled)
}

pub fn aimd_admits(meta: &AccountMeta, in_flight: u32, now_ms: i64) -> bool {
    let retry_clear = meta
        .retry_after_until_ms
        .is_none_or(|until| now_ms >= until);
    retry_clear && in_flight < meta.aimd_window.max(1)
}

#[doc(hidden)]
pub fn now_ms(tx: &Tx) -> i64 {
    tx.now.timestamp_millis()
}

#[doc(hidden)]
pub use akort_accounts::account_health_admits;

/// Whether `account` is active, healthy enough, and has no sign-in mark.
pub fn account_open(account: &v1::Account) -> bool {
    account_status(account) == Some(Status::AccountStatusActive) && account_works(account)
}

/// Healthy enough and without a sign-in mark, whatever its status.
fn account_works(account: &v1::Account) -> bool {
    account_health_admits(account)
        && account
            .sign_in_required
            .as_deref()
            .is_none_or(str::is_empty)
}

/// Only open accounts admit new pins, subject to AIMD and slot capacity.
pub fn account_admits(
    state: &DaemonState,
    in_flight: &InFlight,
    account_key: &str,
    now_ms: i64,
) -> bool {
    let Some(account) = state.get::<v1::Account>(account_key) else {
        return false;
    };
    if !account_open(account) {
        return false;
    }
    if let (Some(used), Some(total)) = (account.slots_used, account.slots_total)
        && used >= total
    {
        return false;
    }
    state
        .internal
        .accounts
        .get(account_key)
        .is_none_or(|meta| aimd_admits(meta, in_flight.on(account_key), now_ms))
}

/// An already-pinned account keeps dispatching while open and clear of retry backoff. One under a forced drain finishes
/// the work its waiting agents are bound to.
pub fn account_dispatch_eligible(state: &DaemonState, account_key: &str, now_ms: i64) -> bool {
    let Some(account) = state.get::<v1::Account>(account_key) else {
        return false;
    };
    let meta = state.internal.accounts.get(account_key);
    let finishes_drain = account_status(account) == Some(Status::AccountStatusDraining)
        && meta.is_some_and(|meta| meta.drain_request.is_some())
        && account_works(account);
    if !account_open(account) && !finishes_drain {
        return false;
    }
    meta.is_none_or(|meta| {
        meta.retry_after_until_ms
            .is_none_or(|until| now_ms >= until)
    })
}

/// The state dir of a disk-backed writer: `akortd.sqlite3` sits directly in it.
#[doc(hidden)]
pub fn tx_state_dir<'t>(tx: &'t Tx) -> Option<&'t std::path::Path> {
    tx.sql
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| std::path::Path::new(path).parent())
}
