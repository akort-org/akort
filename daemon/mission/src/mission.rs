//! Mission, tree and queue decisions plus ⌘K search. Pure functions of the projection and the command.

use crate::error::conflict_with;
#[doc(hidden)]
pub use crate::ledger::{
    bump, descendants, enum_field, expect_revision, meta, mission_of_agent, pause_phase, required,
    revision, target,
};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use crate::outbox::AGENT_OUTBOX_KINDS;
pub use crate::outbox::{
    OUTBOX_KIND_CANCEL_TURN, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER,
    is_agent_outbox_kind,
};

mod agent_state;
#[doc(hidden)]
pub mod ask;
mod attachments;
mod auto_pin;
pub mod blockers;
mod browser_grants;
#[doc(hidden)]
pub mod checkout;
#[doc(hidden)]
pub mod checkout_policy;
mod child_results;
pub mod citations;
mod claim;
mod close_sends;
#[doc(hidden)]
pub mod completion;
pub mod control;
mod create;
pub mod delivery;
mod envelope;
mod guide;
mod intents;
mod interrupted_turn;
mod outbox_decode;
mod owner_recovery;
#[doc(hidden)]
pub mod owner_words;
mod pause;
#[doc(hidden)]
pub mod person_work;
mod pr_history;
mod queue_edit;
#[cfg(any(test, feature = "test-support"))]
mod queue_invariant;
mod queueing;
mod requests;
mod restart;
mod restart_end;
mod resume;
pub mod rotation;
mod safe_restart;
mod search;
mod settlement;
pub(crate) mod start_gate;
mod steer;
mod stop;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
mod threads;
pub mod title;
mod todos;
mod turn_state;
pub mod watchers;
pub mod waves;

#[doc(hidden)]
pub use agent_state::{refresh_mission, set_agent_state};
#[doc(hidden)]
pub use auto_pin::missing_route;
pub(crate) use auto_pin::{SendRoute, pin_best_route};
#[doc(hidden)]
pub use browser_grants::{
    BROWSER_NO_TAB_ATTACHED_CATEGORY, BROWSER_POPUP_GRANT_PREFIX, BROWSER_POPUP_TAB_ACTION_PREFIX,
    BROWSER_TAB_GROUP_ATTACHMENT, BROWSER_USER_ATTACHED_ACTOR, BROWSER_USER_ATTACHED_ATTACHMENT,
    BROWSER_USER_ATTACHED_MISSION, browser_popup_grant_binding_id, browser_popup_grant_key,
    browser_popup_tab_action_id, claimed_popup_binding_ids,
};
#[doc(hidden)]
pub use claim::{IntentClaim, claim_intent, refuse_intent, revalidate_for_dispatch};
use close_sends::close_unsettled_sends;
#[doc(hidden)]
pub use create::{AdmittedMission, archive_mission, create_mission, create_mission_admitted};
#[doc(hidden)]
pub use delivery::send;
pub use envelope::{CancelPhase, CancelResolution, ENVELOPE_FRESH_CONTEXT};
use envelope::{
    ENVELOPE_DRAFT, ENVELOPE_DRAFT_META, ENVELOPE_DRAFT_PREVIEW, ENVELOPE_PROMOTED_ITEM,
    encode_intent,
};
#[cfg(any(test, feature = "test-support"))]
use envelope::{ENVELOPE_ORIGIN, decode_claimed_intent};
pub(crate) use envelope::{
    ENVELOPE_PROGRESS, ENVELOPE_SAFE_RESTART, envelope, unresolved_cancels, with_envelope,
};
#[doc(hidden)]
pub use envelope::{
    cancel_phase, close_held_cancel_in_tx, load_claimed_agent_outbox, resolve_cancel_in_tx,
    stamp_cancel_in_tx,
};
#[doc(hidden)]
pub use guide::generate_guide;
pub use guide::{MAX_GUIDE_ENTRIES, MAX_GUIDE_SUMMARY_BYTES, MAX_GUIDE_TITLE_BYTES, build_guide};
pub use intents::{
    AgentDispatch, AgentDispatchAction, AgentOutboxPayload, AgentOutboxReport, AgentRunner,
    CancelOutboxPayload, DispatchAck, DispatchError, OutboxRetry, ReconcileOutcome,
    RestartEnvelopes, RestartPhase, RestartProgress, RestartRotation, SeedAck, SeedDelivery,
    cancel_intent_key, restart_intent_key, send_intent_key, steer_intent_key,
};
#[doc(hidden)]
pub use intents::{ClaimedAgentIntent, OutboxWorkerGuard, wait_worker_stop, worker_stopped};
#[doc(hidden)]
pub use interrupted_turn::{RUNTIME_GONE_REASON, settle_interrupted_turn};
#[cfg(test)]
use outbox_decode::decode_outbox_payload;
#[doc(hidden)]
pub use outbox_decode::{claimed_dispatch_keys, pending_agent_outbox};
pub use owner_recovery::{HeldRecovery, owner_recovery_authorized, owner_recovery_sessions};
#[doc(hidden)]
pub use owner_recovery::{claim_owner_recovery, owner_recovery_claimed, owner_recovery_targets};
use owner_recovery::{repin_after_stop, repin_route};
#[doc(hidden)]
pub use pause::{pause_tree, reconcile_pause_pending, resume_tree};
pub use pr_history::history_id;
#[doc(hidden)]
pub use pr_history::{
    ARCHIVED_PR_PREFIX, archive_history, delete_pending_pr_outbox, landing_prefix,
    live_landing_intents, merge_queue_state, pr_target, restore_history,
};
#[doc(hidden)]
pub use queue_edit::edit_queue;
use queue_edit::require_current_turn;
pub(crate) use queue_edit::unsettled_send_or_restart;
pub(crate) use queueing::park_spawn_task;
#[doc(hidden)]
pub use requests::answer_request;
#[doc(hidden)]
pub use restart::restart_agent;
pub(crate) use restart::{restart_in_tx, restart_seeded_in_tx};
#[doc(hidden)]
pub use restart_end::{RestartEnd, fail_restart, restart_transient};
pub use resume::OWNER_RECOVERED_COLD;
pub(crate) use resume::continue_pending_sends;
#[doc(hidden)]
pub use resume::{report_cold_recovery, resume_agent};
pub(crate) use safe_restart::stamp_delivery_reserved;
#[doc(hidden)]
pub use safe_restart::{
    SafeRestartBegin, SteerFence, begin_safe_restart_in_tx, safe_restart_owner,
    send_never_reserved, steer_fence_in_tx,
};
#[doc(hidden)]
pub use search::search;
#[doc(hidden)]
pub use settlement::{
    ClaimSettlement, Dispatched, fail_dispatched, fence_uncertain, requeue_claim, settle_dispatched,
};
#[doc(hidden)]
pub use steer::steer;
#[doc(hidden)]
pub use stop::{stop_agent, stop_all, stop_subtree};
pub use threads::sanitize_attachment_field;
use threads::{MAX_INLINE_EXCERPT, MAX_QUEUE_PREVIEW, thread_agent, truncate_utf8};
#[doc(hidden)]
pub use todos::update_todo;
#[doc(hidden)]
pub use turn_state::settle_turn;
#[doc(hidden)]
pub use watchers::set_watcher;

#[cfg(test)]
mod attachments_tests;
#[cfg(test)]
mod tests;
