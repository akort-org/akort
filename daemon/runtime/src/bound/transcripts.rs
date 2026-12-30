use akort_daemon_authz::authz::cross_read::window::select_transcript_window_sql;
use akort_daemon_authz::authz::cross_read::{
    BoundedTranscriptPage, TranscriptTarget, authorize_cross_mission_read, read_cut_from_sql,
    render_transcript_page, validate_transcript_bounds,
};
use akort_proto::v1;
use serde_json::Value;
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};

/// Authorizes and reads one bounded page in a single WAL snapshot, returning both canonical
/// redacted `v1::TranscriptItem` rows + read cursor (`at`) and the sized MCP JSON payload.
///
/// The shared `DaemonState` read lock is held ONLY to pin the SQLite WAL snapshot (`read_cut_from_sql`)
/// and authorize the caller (`authorize_cross_mission_read`), then released immediately before any
/// transcript row is read from SQLite `transcript_items`. Redaction, JSON rendering, token budgeting, and
/// truncation run after both the read lock and SQLite transaction are released.
///
/// `bounds.max_tokens` (from [`MIN_TRANSCRIPT_READ_TOKENS`] up to `MAX_TRANSCRIPT_READ_TOKENS`)
/// budgets the serialized transcript payload JSON (`estimate_tokens`), including:
/// - Transcript payload envelope fields: `items`, `next_after_ordinal`, `thread_id`.
/// - Per-item rendered fields: `ordinal`, `turn_id`, `kind`, optional `text` (`text`, `tool`,
///   `spawn`, `approval`, `marker`), optional `truncated: true`, and kind-specific string metadata
///   (`author_id`, `tool_key`, `child_agent_id`, `role_key`, `request_id`, `marker_id`, `ref_id`,
///   `from_account_key`, `to_account_key`).
///
/// Unrendered proto fields (`ref`, `wave_id`, `occurred_at`, `attachments`, `continuation_ref`,
/// `author_role`, `author_label`) are omitted from the MCP payload and do not count toward
/// `max_tokens`. Outer MCP gateway additions (`next_step`, spill metadata, JSON-RPC /
/// `CallToolResult` envelope) are applied after sizing and are outside `max_tokens`.
pub async fn read_transcript_page(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<BoundedTranscriptPage, Status> {
    read_transcript_page_for_window(daemon, actor, target, bounds, None).await
}

/// [`read_transcript_page`] that refuses `window`'s environment or cut against the pinned SQL cut before reading rows.
pub async fn read_transcript_page_for_window(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
    window: Option<&v1::Window>,
) -> Result<BoundedTranscriptPage, Status> {
    validate_transcript_bounds(&bounds).map_err(Status::invalid_argument)?;
    let state = daemon.store.state.clone();
    let actor = actor.clone();
    let requested = window.cloned();
    let (cut, window) = daemon
        .store
        .read_sql(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // Pin the SQLite WAL snapshot while `state.read()` blocks writer commits, authorize,
            // and drop `state` immediately so zero transcript rows are scanned under the read lock.
            let pinned = {
                let state_guard = state.read();
                let cut = read_cut_from_sql(&tx)?;
                cut.check_window(requested.as_ref()).and_then(|()| {
                    authorize_cross_mission_read(&tx, &state_guard, &actor, &target)
                        .map(|thread_id| (cut, thread_id))
                })
            };
            let result = match pinned {
                Ok((cut, thread_id)) => {
                    let window = select_transcript_window_sql(&tx, &thread_id, &bounds)?;
                    Ok((cut, window))
                }
                Err(status) => Err(status),
            };
            tx.rollback()?;
            Ok(result)
        })
        .await??;
    render_transcript_page(&window, &bounds, cut)
}

/// MCP convenience wrapper over [`read_transcript_page`] returning the budgeted JSON payload.
pub async fn read_transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<Value, Status> {
    Ok(read_transcript_page(daemon, actor, target, bounds)
        .await?
        .mcp_payload)
}
