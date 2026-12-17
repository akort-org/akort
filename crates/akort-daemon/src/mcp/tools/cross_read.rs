// SPDX-License-Identifier: AGPL-3.0-only
//! `akort.subtree_read` action `read_transcript`: validated bounds, then one actor-scoped read through `authz::cross_read`, never the unauthenticated `AkortDaemon::read`.

use akort_proto::v1;

use super::*;
use crate::authz::cross_read::{MIN_TRANSCRIPT_READ_TOKENS, TranscriptTarget, read_transcript};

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
        (Some(agent), None) => TranscriptTarget::Agent(agent.to_owned()),
        (None, Some(thread)) => TranscriptTarget::Thread(thread.to_owned()),
        _ => {
            return Err(McpError::InvalidArgument(
                "exactly one of agent_id and thread_id is required".into(),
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
    akort_proto::validate_transcript_read(&bounds)
        .map_err(|error| McpError::InvalidArgument(error.to_string()))?;
    if bounds
        .max_tokens
        .is_some_and(|max| max < MIN_TRANSCRIPT_READ_TOKENS)
    {
        return Err(McpError::InvalidArgument(format!(
            "max_tokens must be at least {MIN_TRANSCRIPT_READ_TOKENS}"
        )));
    }
    read_transcript(daemon, actor, target, bounds)
        .await
        .map(|page| (page, false))
        .map_err(McpError::from)
}
