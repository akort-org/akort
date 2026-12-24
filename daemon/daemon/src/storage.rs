//! SQLite WAL event store: one writer thread per state database, an atomic commit of projection
//! rows + ordered events + receipt + outbox, and short read transactions on a separate connection.

mod event_usage;
mod events;
mod flush;
mod grants;
mod migrations;
mod model_approval;
mod open;
mod projection;
mod prune;
mod readers;
mod receipts;
mod rows;
mod scrub;
mod snapshot;
mod staged;
mod store;
mod tx;
mod update_resume;
mod writer;

pub use events::{EventPage, LogBounds, LoggedEvent, change_identity, log_bounds, read_events};
pub use flush::CommitBatch;
pub use grants::{
    LaneCompletionWitness, ThreadReadGrant, active_thread_read_grant, insert_thread_read_grant,
    read_lane_completion_witness, record_lane_completion_witness, revoke_thread_read_grant,
};
pub use migrations::{LATEST_SCHEMA_VERSION, migrate_through};
pub use model_approval::{
    IMPLICIT_MODEL_POLICY_REVISION, ResolvedSpawn, consume_model_approval, validate_account_home,
    verify_model_approval_grant,
};
pub use open::{DATABASE_FILE, PreflightReport, preflight_state_dir};
pub use receipts::{
    RECEIPT_FORMAT_VERSION, canonical_legacy_target, command_digest, lookup_receipt,
};
pub use rows::{delete_scheduled_task_row, upsert_scheduled_task_row};
pub use scrub::{CREDENTIAL_SCRUB_PENDING_KEY, CREDENTIAL_VERIFIER_VERSION, schema_version};
pub use snapshot::{checkpoint_and_snapshot_db, sha256_file_hex};
pub use tx::Tx;
pub use update_resume::{
    UPDATE_RESUME_OUTBOX_KIND, UpdateActivation, UpdateResumeEntry, UpdateResumeIntent,
    UpdateResumeList, abandon_update_resume_intents, commit_update_activation,
    complete_update_agent_resume, dedup_update_resume_entries, ensure_update_activation_committed,
    environment_id_of, get_update_activation, get_update_resume_list, has_update_activation_tables,
    import_update_resume_handoff, list_pending_update_resume_agents, mark_update_agent_resumed,
    put_update_resume_entries, put_update_resume_list, resumed_update_agents,
    settle_update_resume_intent, update_resume_intent_key,
};
pub use writer::{Accepted, CommandEnvelope, Decision};

pub(crate) use events::with_coherent_snapshot;
pub(crate) use flush::blob_payload;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use migrations::migrate_probed;
pub(crate) use open::OpenOptions;
pub(crate) use projection::Projection;
pub(crate) use prune::{PruneLimits, PrunedBatch, Removed};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use readers::READERS;
pub(crate) use rows::{read_commit_dag_outcome, write_commit_dag_outcome};
pub(crate) use scrub::{
    read_meta, schema_version_conn, scrub_legacy_pairing_credentials, set_meta,
};
pub(crate) use store::{Store, run_detached};
pub(crate) use writer::PreReplayGuard;

#[cfg(test)]
mod tests;
