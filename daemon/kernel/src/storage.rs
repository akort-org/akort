//! SQLite WAL event store: one writer thread per state database, an atomic commit of projection
//! rows + ordered events + receipt + outbox, and short read transactions on a separate connection.

#[doc(hidden)]
pub mod codec;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod commit_check;
mod event_usage;
mod events;
mod flush;
mod grants;
mod internal_rows;
mod meta;
mod migrations;
mod model_approval;
mod open;
mod projection;
mod prune;
mod raw_rows;
mod readers;
mod receipts;
mod rows;
mod snapshot;
mod staged;
mod store;
mod tx;
mod update_resume;
mod wake;
mod writer;
mod writer_failure;

pub use events::{EventPage, LogBounds, LoggedEvent, change_identity, log_bounds, read_events};
pub use flush::CommitBatch;
pub use grants::{
    LaneCompletionWitness, ThreadReadGrant, active_thread_read_grant, insert_thread_read_grant,
    read_lane_completion_witness, record_lane_completion_witness, revoke_thread_read_grant,
};
pub use meta::schema_version;
pub use migrations::{LATEST_SCHEMA_VERSION, migrate_schema, refuse_foreign_database};
pub use model_approval::{
    IMPLICIT_MODEL_POLICY_REVISION, ResolvedSpawn, consume_model_approval, validate_account_home,
    verify_model_approval_grant,
};
pub use open::{DATABASE_FILE, PreflightReport, preflight_state_dir};
pub use receipts::{command_digest, lookup_receipt};
pub use snapshot::{checkpoint_and_snapshot_db, sha256_file_hex};
pub use tx::Tx;
pub use update_resume::{
    UPDATE_RESUME_OUTBOX_KIND, UpdateActivation, UpdateResumeEntry, UpdateResumeIntent,
    UpdateResumeList, abandon_update_resume_intents, commit_update_activation,
    complete_update_agent_resume, dedup_update_resume_entries, ensure_update_activation_committed,
    environment_id_of, get_update_activation, get_update_resume_list, import_update_resume_handoff,
    list_pending_update_resume_agents, mark_update_agent_resumed, put_update_resume_entries,
    put_update_resume_list, resumed_update_agents, settle_update_resume_intent,
    update_resume_intent_key,
};
pub use writer::{Accepted, CommandEnvelope, Decision};
pub use writer_failure::{WriterFailure, WriterFailureHook, in_writer_context};

#[doc(hidden)]
pub use events::with_coherent_snapshot;
#[doc(hidden)]
pub use flush::blob_payload;
#[doc(hidden)]
pub use meta::{read_meta, schema_version_conn, set_meta};
#[doc(hidden)]
pub use open::OpenOptions;
#[doc(hidden)]
pub use projection::Projection;
#[doc(hidden)]
pub use prune::{PruneLimits, PrunedBatch, Removed};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use readers::READERS;
#[doc(hidden)]
pub use rows::{read_commit_dag_outcome, write_commit_dag_outcome};
#[doc(hidden)]
pub use store::{Store, run_detached};
#[doc(hidden)]
pub use wake::Wakes;
#[doc(hidden)]
pub use writer::PreReplayGuard;

#[cfg(test)]
mod tests;
