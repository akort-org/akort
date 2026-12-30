// SPDX-License-Identifier: AGPL-3.0-only

//! Wire limits for message citations and send requests.

use std::collections::HashSet;

use crate::limits::{MAX_ATTACHMENTS_PER_ITEM, above, invalid};
use crate::{ConversionError, optional_enum, require_id, v1};

pub const MAX_CITATIONS_PER_MESSAGE: usize = 16;
pub const MAX_CITATION_ID_BYTES: usize = 64;
pub const MAX_CITATION_SOURCE_ITEM_ID_BYTES: usize = 128;
pub const MAX_CITATION_QUOTED_TEXT_BYTES: usize = 4_096;
pub const MAX_CITATION_COMMENT_BYTES: usize = 2_048;
pub const MAX_CITATION_CONTEXT_BYTES: usize = 256;

fn bounded_trimmed(field: &'static str, value: &str, max: usize) -> Result<(), ConversionError> {
    if value.trim().is_empty() {
        return Err(ConversionError::Missing { field });
    }
    above(field, value.len(), max)
}

pub fn validate_citations(citations: &[v1::MessageCitation]) -> Result<(), ConversionError> {
    above("citations", citations.len(), MAX_CITATIONS_PER_MESSAGE)?;
    let mut seen = HashSet::with_capacity(citations.len());
    for c in citations {
        for (f, v, max) in [
            ("citations.id", &c.id, MAX_CITATION_ID_BYTES),
            (
                "citations.source_item_id",
                &c.source_item_id,
                MAX_CITATION_SOURCE_ITEM_ID_BYTES,
            ),
            (
                "citations.quoted_text",
                &c.quoted_text,
                MAX_CITATION_QUOTED_TEXT_BYTES,
            ),
        ] {
            bounded_trimmed(f, v, max)?;
        }
        if c.id.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            return Err(invalid(
                "citations.id",
                "must not contain control characters or whitespace",
            ));
        }
        if !seen.insert(c.id.as_str()) {
            return Err(invalid("citations.id", "duplicate citation id"));
        }
        if c.source_item_id.chars().any(char::is_control) {
            return Err(invalid(
                "citations.source_item_id",
                "must not contain control characters",
            ));
        }
        if c.end_offset < c.start_offset {
            return Err(invalid(
                "citations.end_offset",
                "end_offset must be greater than or equal to start_offset",
            ));
        }
        for (f, len, max) in [
            (
                "citations.comment",
                c.comment.len(),
                MAX_CITATION_COMMENT_BYTES,
            ),
            (
                "citations.prefix",
                c.prefix.len(),
                MAX_CITATION_CONTEXT_BYTES,
            ),
            (
                "citations.suffix",
                c.suffix.len(),
                MAX_CITATION_CONTEXT_BYTES,
            ),
        ] {
            above(f, len, max)?;
        }
    }
    Ok(())
}

pub fn validate_send_request(req: &v1::SendRequest) -> Result<(), ConversionError> {
    validate_citations(&req.citations)?;
    let mode = optional_enum::<v1::SendDeliveryMode>("delivery_mode", req.delivery_mode)?;
    if mode == Some(v1::SendDeliveryMode::Steer) && req.fresh_context {
        return Err(invalid(
            "fresh_context",
            "fresh_context cannot be combined with Steer delivery mode",
        ));
    }
    if let Some(turn_id) = &req.expected_turn_id {
        if turn_id.is_empty() {
            return Err(invalid("expected_turn_id", "expected_turn_id is empty"));
        }
        if !matches!(
            mode,
            Some(v1::SendDeliveryMode::Steer | v1::SendDeliveryMode::Restart)
        ) {
            return Err(invalid(
                "expected_turn_id",
                "expected_turn_id needs Steer or Restart delivery mode",
            ));
        }
    }
    above(
        "attachment_refs",
        req.attachment_refs.len(),
        MAX_ATTACHMENTS_PER_ITEM,
    )?;
    let mut seen_ids = HashSet::with_capacity(req.attachment_refs.len());
    for reference in &req.attachment_refs {
        require_id("attachment_refs.id", &reference.id)?;
        if !seen_ids.insert(reference.id.as_str()) {
            return Err(invalid("attachment_refs.id", "duplicate attachment ref id"));
        }
    }
    Ok(())
}
