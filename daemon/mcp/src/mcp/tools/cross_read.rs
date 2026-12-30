// SPDX-License-Identifier: AGPL-3.0-only
//! `akort.subtree_read` action `read_transcript`: validated bounds, then one actor-scoped read through `authz::cross_read`, never the unauthenticated `AkortDaemon::read`.
//!
//! `max_tokens` budgets the serialized transcript payload JSON returned by `read_transcript`
//! (measured with `estimate_tokens`), not only `items[*].text`. Counted fields are the transcript
//! payload object (`items`, `next_after_ordinal`, `thread_id`) plus every rendered item field
//! (`ordinal`, `turn_id`, `kind`, optional `text`, optional `truncated`, and kind-specific string
//! metadata: `author_id`, `tool_key`, `child_agent_id`, `role_key`, `request_id`, `marker_id`,
//! `ref_id`, `from_account_key`, `to_account_key`). Omitted proto fields (`ref`, `wave_id`,
//! `occurred_at`, `attachments`, `continuation_ref`, `author_role`, `author_label`) are not
//! rendered and do not count toward `max_tokens`.
//!
//! Note: `max_tokens` caps only this transcript payload. After sizing, the MCP dispatch and gateway
//! layers may attach `next_step` guidance (or spill metadata) and wrap the result in the MCP
//! `CallToolResult` / JSON-RPC envelope; those outer additions are outside `max_tokens`.

use akort_daemon_authz::authz::cross_read::{TranscriptTarget, validate_transcript_bounds};
use akort_daemon_runtime::bound::transcripts::read_transcript;
use akort_proto::v1;

use super::*;

pub(super) async fn dispatch_read_transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    use v1::transcript_read_bounds::Start;
    reject_unknown_keys(
        args,
        &[
            "agent_id",
            "thread_id",
            "after_ordinal",
            "tail",
            "max_tokens",
            "max_items",
        ],
    )?;
    let target = match (opt_str(args, "agent_id")?, opt_str(args, "thread_id")?) {
        (Some(agent), None) if !agent.is_empty() => TranscriptTarget::Agent(agent.to_owned()),
        (None, Some(thread)) if !thread.is_empty() => TranscriptTarget::Thread(thread.to_owned()),
        _ => {
            return Err(McpError::InvalidArgument(
                "exactly one non-empty agent_id or thread_id is required".into(),
            ));
        }
    };
    let start = match (opt_u64(args, "after_ordinal")?, opt_u32(args, "tail")?) {
        (Some(_), Some(_)) => {
            return Err(McpError::InvalidArgument(
                "after_ordinal and tail are mutually exclusive".into(),
            ));
        }
        (Some(ordinal), None) => Some(Start::AfterOrdinal(ordinal)),
        (None, Some(tail)) => Some(Start::Tail(tail)),
        (None, None) => None,
    };
    let bounds = v1::TranscriptReadBounds {
        start,
        max_tokens: opt_u32(args, "max_tokens")?,
        max_items: opt_u32(args, "max_items")?,
    };
    validate_transcript_bounds(&bounds).map_err(McpError::InvalidArgument)?;
    read_transcript(daemon, actor, target, bounds)
        .await
        .map(|page| (page, false))
        .map_err(McpError::from)
}
