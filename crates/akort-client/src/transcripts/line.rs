//! The user-facing line of one transcript row.

use std::borrow::Cow;

use crate::v1::{TranscriptItem, transcript_item::Body};

/// One transcript row as a user-facing line; empty rows say nothing.
pub fn transcript_line(item: &TranscriptItem) -> Option<Cow<'_, str>> {
    let says = |text: &str| !text.trim().is_empty();
    match item.body.as_ref()? {
        Body::Text(text) if says(&text.text) => Some(Cow::Borrowed(&text.text)),
        Body::Tool(tool) if says(&tool.summary) => {
            Some(Cow::Owned(format!("{}: {}", tool.tool_key, tool.summary)))
        }
        Body::Marker(marker) if says(&marker.label) => Some(Cow::Borrowed(&marker.label)),
        Body::Spawn(spawn) if says(&spawn.title) => {
            Some(Cow::Owned(format!("Spawned {}", spawn.title)))
        }
        Body::Approval(approval) if says(&approval.summary) => {
            Some(Cow::Borrowed(&approval.summary))
        }
        Body::Handoff(handoff) if says(&handoff.to_account_key) => Some(Cow::Owned(format!(
            "Handed off to {}",
            handoff.to_account_key
        ))),
        _ => None,
    }
}
