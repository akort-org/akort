//! Mission decisions of the mission crate, plus the items of higher crates.

pub mod rotation;
pub mod title;
pub mod watchers;
pub mod waves;

pub use akort_daemon_mission::mission::{
    AgentDispatch, AgentDispatchAction, AgentOutboxPayload, AgentOutboxReport, AgentRunner,
    CancelOutboxPayload, CancelPhase, CancelResolution, DispatchAck, DispatchError,
    ENVELOPE_FRESH_CONTEXT, HeldRecovery, MAX_GUIDE_ENTRIES, MAX_GUIDE_SUMMARY_BYTES,
    MAX_GUIDE_TITLE_BYTES, OUTBOX_KIND_CANCEL_TURN, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND,
    OUTBOX_KIND_STEER, OWNER_RECOVERED_COLD, OutboxRetry, ReconcileOutcome, RestartEnvelopes,
    RestartPhase, RestartProgress, RestartRotation, SeedAck, SeedDelivery, build_guide,
    cancel_intent_key, format_send_payload_with_attachments, history_id, is_agent_outbox_kind,
    owner_recovery_authorized, owner_recovery_sessions, restart_intent_key, send_intent_key,
    steer_intent_key,
};

pub mod citations {
    pub use akort_daemon_mission::mission::citations::{
        decode_queued_attachments, encode_queued_attachments, format_turn_payload,
        from_queued_citations, to_queued_citations, validate_send_request_in_tx,
    };
}

pub mod control {
    pub use akort_daemon_mission::mission::control::{
        STAGE_CHECK_UNMET, applicable_stages, ask_parent, completion_gate, effective_runtime_mode,
        escalatable, escalate, mission_interaction_mode, nudge_unmet, on_turn_end,
        reopen_checks_for, set_permissions, stage_blockers, unmet_required_stages, update_stage,
    };
}

pub mod delivery {}
