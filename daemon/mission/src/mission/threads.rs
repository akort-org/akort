use akort_proto::v1;

use crate::error::{invalid, not_found};
use crate::ledger::mission_of_agent;
use crate::state::ref_id;
use crate::storage::Tx;

pub(super) fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

/// The one agent a thread-addressed command targets and its canonical stored target; contradictions are rejected.
pub(super) fn thread_agent(
    tx: &Tx,
    target: &v1::Target,
) -> Result<(v1::Agent, v1::Target), crate::error::Rejection> {
    let thread_id = non_empty(&target.thread_id);
    let agent = match non_empty(&target.entity_id) {
        Some(agent_id) => tx
            .get::<v1::Agent>(agent_id)
            .cloned()
            .ok_or_else(not_found)?,
        None => tx
            .rows::<v1::Agent>()
            .values()
            .find(|agent| Some(agent.thread_id.as_str()) == thread_id)
            .cloned()
            .ok_or_else(|| {
                if thread_id.is_some() {
                    not_found()
                } else {
                    invalid()
                }
            })?,
    };
    let agent_id = ref_id(&agent.r#ref);
    let mission_id = mission_of_agent(tx.state(), &agent_id).filter(|m| !m.is_empty());
    if thread_id.is_some_and(|thread| thread != agent.thread_id)
        || non_empty(&target.mission_id)
            .is_some_and(|mission| mission_id.as_deref() != Some(mission))
    {
        return Err(invalid());
    }
    let stored_target = v1::Target {
        environment_id: tx.env.to_owned(),
        mission_id,
        thread_id: Some(agent.thread_id.clone()),
        entity_id: Some(agent_id),
        ..Default::default()
    };
    Ok((agent, stored_target))
}

pub(super) const MAX_INLINE_EXCERPT: usize = 64 * 1024;
pub(super) const MAX_QUEUE_PREVIEW: usize = 4096;

pub(super) fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

const ATTACHMENT_BLOCK_HEADER: &str =
    "[Attachments — fetch bytes via akort artifact fetch / FetchArtifact]";

fn sanitize_attachment_field(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{2028}'
                        | '\u{2029}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{061C}'
                )
            {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Formats the agent turn payload with verified attachment references while keeping transcript text clean.
pub fn format_send_payload_with_attachments(
    body_text: &str,
    attachments: &[v1::Attachment],
) -> String {
    if attachments.is_empty() {
        return body_text.to_owned();
    }
    let mut block = String::from(ATTACHMENT_BLOCK_HEADER);
    for attachment in attachments {
        let id = sanitize_attachment_field(&attachment.id);
        let name = sanitize_attachment_field(&attachment.name);
        let name = if name.is_empty() {
            "(unnamed)"
        } else {
            name.as_str()
        };
        let media_type = sanitize_attachment_field(&attachment.media_type);
        let sha256 = sanitize_attachment_field(&attachment.sha256);
        let _ = std::fmt::Write::write_fmt(
            &mut block,
            format_args!(
                "\n- artifact_id={id} name={name} media_type={media_type} bytes={} sha256={sha256}",
                attachment.byte_size
            ),
        );
    }
    if body_text.trim().is_empty() {
        block
    } else {
        format!("{}\n\n{block}", body_text.trim_end_matches(['\r', '\n']))
    }
}
