use akort_proto::v1;
use akort_proto::v1::IssueCode;
use prost::Message;
use rusqlite::params;

use super::{MAX_INLINE_EXCERPT, truncate_utf8};
use crate::clock::ts;
use crate::error::{Rejection, invalid, issue};
use crate::state::QueuedCitation;
use crate::storage::Tx;

pub fn format_turn_payload(
    body_text: &str,
    attachments: &[v1::Attachment],
    citations: &[v1::MessageCitation],
) -> String {
    let base = super::format_send_payload_with_attachments(body_text, attachments);
    if citations.is_empty() {
        return base;
    }
    let block = akort_chat_ux::format_citations_block(citations);
    if base.trim().is_empty() {
        block
    } else {
        format!("{block}\n\n{base}")
    }
}

pub fn validate_send_request_in_tx(
    request: &v1::SendRequest,
) -> Result<Option<v1::SendDeliveryMode>, Rejection> {
    akort_proto::validate_send_request(request).map_err(|_| invalid())?;
    akort_proto::optional_enum::<v1::SendDeliveryMode>("delivery_mode", request.delivery_mode)
        .map_err(|_| invalid())
}

pub fn to_queued_citations(citations: &[v1::MessageCitation]) -> Vec<QueuedCitation> {
    citations
        .iter()
        .map(|c| QueuedCitation {
            id: c.id.clone(),
            source_item_id: c.source_item_id.clone(),
            quoted_text: c.quoted_text.clone(),
            comment: c.comment.clone(),
            start_offset: c.start_offset,
            end_offset: c.end_offset,
            prefix: c.prefix.clone(),
            suffix: c.suffix.clone(),
        })
        .collect()
}

pub fn from_queued_citations(citations: &[QueuedCitation]) -> Vec<v1::MessageCitation> {
    citations
        .iter()
        .map(|c| v1::MessageCitation {
            id: c.id.clone(),
            source_item_id: c.source_item_id.clone(),
            quoted_text: c.quoted_text.clone(),
            comment: c.comment.clone(),
            start_offset: c.start_offset,
            end_offset: c.end_offset,
            prefix: c.prefix.clone(),
            suffix: c.suffix.clone(),
        })
        .collect()
}

pub fn encode_queued_attachments(attachments: &[v1::Attachment]) -> Vec<Vec<u8>> {
    attachments.iter().map(Message::encode_to_vec).collect()
}

pub(super) const UNREADABLE_ATTACHMENT_REASON: &str = "An attachment of the queued message cannot be read, so the message was not sent. Remove it and send it again with the file attached.";

/// The attachments of queue item `item_id`; one that cannot be decoded refuses them all, so no message runs without its files.
pub fn decode_queued_attachments(
    item_id: &str,
    raw: &[Vec<u8>],
) -> Result<Vec<v1::Attachment>, Rejection> {
    raw.iter()
        .enumerate()
        .map(|(position, bytes)| {
            v1::Attachment::decode(bytes.as_slice()).map_err(|error| {
                tracing::error!(%item_id, position, %error, "queued attachment cannot be decoded");
                issue(IssueCode::Unsupported).with_reason(UNREADABLE_ATTACHMENT_REASON)
            })
        })
        .collect()
}

pub(super) fn next_ordinal(tx: &Tx, thread_id: &str) -> Result<u64, Rejection> {
    let newest = tx.transcripts().max_ordinal(thread_id);
    Ok(newest.map_err(crate::transcript::unreadable)? + 1)
}

fn persist_attachments(tx: &Tx, item_id: &str, list: &[v1::Attachment]) -> Result<(), Rejection> {
    let now_ms = tx.now.timestamp_millis().max(0);
    for (pos, a) in list.iter().enumerate() {
        let size = i64::try_from(a.byte_size).unwrap_or(i64::MAX);
        tx.sql
            .execute(
                "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, filename, size_bytes, sha256, created_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![item_id, pos as i64, a.id, a.media_type, a.name, size, a.sha256, now_ms],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn put_owner_item(
    tx: &mut Tx,
    agent: &v1::Agent,
    turn_id: String,
    wave_id: String,
    full_text: &str,
    source_ref: Option<v1::Ref>,
    attachments: Vec<v1::Attachment>,
    citations: Vec<v1::MessageCitation>,
) -> Result<Option<v1::Ref>, Rejection> {
    let id = tx.next_id("transcript");
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    persist_attachments(tx, &id, &attachments)?;
    // Without a source to continue from, a cut would lose the rest, so the item keeps the whole text.
    let (text, continuation_ref) = match source_ref {
        Some(source) if full_text.len() > MAX_INLINE_EXCERPT => (
            truncate_utf8(full_text, MAX_INLINE_EXCERPT).to_owned(),
            Some(source),
        ),
        _ => (full_text.to_owned(), None),
    };
    let item = v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id,
        wave_id,
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: tx.actor.to_owned(),
            text,
            continuation_ref,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
            author_label: Some("Owner".to_owned()),
        })),
        attachments,
        citations,
    };
    let res = item.r#ref.clone();
    tx.put(item);
    Ok(res)
}

/// Takes an owner's message out of the transcript again, with its attachment rows.
pub(super) fn remove_owner_item(tx: &mut Tx, id: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "DELETE FROM transcript_attachments WHERE item_id = ?1",
            params![id],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.remove::<v1::TranscriptItem>(id);
    Ok(())
}
