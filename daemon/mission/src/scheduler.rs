//! Routing and recovery decisions: sticky account pins, AIMD admission for burst 429s, Tier 1 pool
//! rollover, Tier 2 ordered fallback chains, failback modes, account lifecycle and recovery batches.

#[cfg(test)]
use akort_daemon_routing::families;
#[cfg(test)]
use akort_proto::v1;
#[cfg(test)]
use akort_proto::v1::{
    AccountHealth, AccountLifecycleStatus as Status, AgentState, ErrorClass, IssueCode,
    RouteExecutionMode,
};
#[cfg(test)]
use rusqlite::params;

pub(crate) use crate::capacity::account_health_admits;
#[cfg(test)]
pub(crate) use crate::capacity::now_ms;
#[doc(hidden)]
pub use crate::capacity::tx_state_dir;
pub use crate::capacity::{
    DEFAULT_ACCOUNT_CAPACITY, InFlight, account_admits, account_dispatch_eligible, aimd_admits,
};
#[cfg(test)]
use crate::clock::ts;
use crate::spawn_admission::governance_rejection;
#[cfg(test)]
use crate::state::{AccountMeta, DaemonState, PendingRouteSwitch};
#[cfg(test)]
use crate::storage::Tx;

mod account_status;
mod accounts;
#[doc(hidden)]
pub mod credential;
mod dispatch_governance;
mod exhausted;
mod failback;
mod forced_drain;
pub(crate) mod initial_route;
mod outage;
mod overlay;
mod parked_route;
mod pending_route;
mod pin;
mod policy;
mod provider_report;
mod reconnect;
mod recovery;
mod review_family;
mod review_slot;
mod rollover;
mod set_route;
pub(crate) mod spawn;
mod spawn_task;
mod turn_boundary;
mod unbound;
mod waiting;
#[doc(hidden)]
pub use account_status::set_account_status;
#[cfg(test)]
use accounts::admitting_accounts;
pub(crate) use accounts::pool_error;
pub use accounts::{
    ErrorOutcome, MAX_RESUME_SELECTION, Reaction, aimd_grow, aimd_halve, ranked_accounts, react,
};
#[doc(hidden)]
pub use accounts::{advance_congestion_window, sourced_ranked_accounts};
use accounts::{report_missing_source, resolve_route_account, route_accounts};
use dispatch_governance::dispatch_endpoint_fingerprint;
pub(crate) use exhausted::leave_before_claim;
#[doc(hidden)]
pub use exhausted::{refused_for_quota, requeue_off_exhausted_in_tx};
#[doc(hidden)]
pub use failback::failback;
pub(crate) use failback::policy_primary;
#[doc(hidden)]
pub use forced_drain::continue_forced_drains;
#[doc(hidden)]
pub use initial_route::admitted_failover_account;
pub(crate) use initial_route::pin_initial_route;
pub use outage::{
    OutageHold, ProofClass, RATE_LIMIT_HOLD_MS, Recovery, RetryAt, account_probe_epoch,
    outage_holds, outage_resume_text, retry_at,
};
#[doc(hidden)]
pub use outage::{
    outage_rejected_in_tx, outage_terminal_in_tx, probe_failed_in_tx, recover_account_in_tx,
};
pub(crate) use overlay::clear_overlay;
#[cfg(test)]
use overlay::set_overlay;
#[cfg(any(test, feature = "test-support"))]
use parked_route::parked_route_for_approval;
pub(crate) use parked_route::{retire_parked_route, settle_pending_route};
#[cfg(any(test, feature = "test-support"))]
use pending_route::apply_manual_route_switch;
#[cfg(test)]
use pending_route::pending_route_device;
pub(crate) use pending_route::{
    awaits_dispatch_approval, has_carded_route, has_pending_route, on_route_landed,
    parked_switch_card,
};
pub(crate) use pin::release_pin;
#[doc(hidden)]
pub use pin::{
    complete_pending_disconnect, continue_turn, install_pin, release_account_reservation,
    reserve_account_slot, turn_reconciled,
};
use policy::policy_id;
pub use policy::{RouteCandidate, policy_routes, resolve_policy, validate_route};
#[doc(hidden)]
pub use policy::{set_fallback_chain, set_fallback_policy};
#[doc(hidden)]
pub use provider_report::{report_green, report_provider_error};
#[doc(hidden)]
pub use reconnect::{CredentialCheck, ReconnectEvidence, SignIn};
#[doc(hidden)]
pub use recovery::{load_attempt_remaining, load_outcomes, recovery_pause, resume_all};
#[cfg(test)]
use review_family::waits_on_cross_family_quota;
use review_family::{cross_family_ok, reviewer_author};
use rollover::admitted_account;
#[doc(hidden)]
pub use rollover::rollover;
#[doc(hidden)]
pub use set_route::set_agent_route;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use spawn::mission_active_agent_count;
#[doc(hidden)]
pub use spawn::spawn;
#[cfg(test)]
pub(crate) use spawn::spawn_triggers_design_gate;
pub use spawn::{MAX_ACTIVE_AGENTS_PER_MISSION, implement_slice_fits};
pub use spawn_task::MAX_SPAWN_TASK_TEXT;
#[doc(hidden)]
pub use turn_boundary::turn_boundary;
#[doc(hidden)]
pub use unbound::{Bound, Unbound, unbound_from_pin};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use waiting::held_route_fits;
pub(crate) use waiting::{ExhaustedSources, parked_decision, waiting_on_account};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod tests;
