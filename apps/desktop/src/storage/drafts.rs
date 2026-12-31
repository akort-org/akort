//! JSON of composer drafts and of messages on their way out.

use std::collections::BTreeMap;

use akort_client::{DraftAttachment, DraftContent, HeldMessage, LocalState, v1};

use super::{
    OLDER_BUILD, take_array, take_field, take_nonempty_string, take_object, take_string, take_u32,
    take_u64,
};
use crate::handoff::json::{Value, escape_string};

type Fields = Vec<(String, Value)>;

pub(super) fn encode(out: &mut String, state: &LocalState) {
    out.push_str(",\"drafts\":");
    encode_list(out, state.drafts.iter(), |out, (thread_id, content)| {
        string(out, "{", "thread_id", thread_id);
        encode_content(out, content);
        out.push('}');
    });
    for (key, messages) in [
        ("sending", &state.sending),
        ("handed_over", &state.handed_over),
    ] {
        out.push_str(&format!(",\"{key}\":"));
        encode_list(out, messages.values(), |out, message| {
            string(out, "{", "request_id", &message.request_id);
            string(out, ",", "thread_id", &message.thread_id);
            encode_content(out, &message.content);
            out.push('}');
        });
    }
}

fn encode_content(out: &mut String, content: &DraftContent) {
    let DraftContent {
        text,
        citations,
        attachments,
        edited_at_ms,
    } = content;
    string(out, ",", "text", text);
    out.push_str(",\"citations\":");
    encode_list(out, citations.iter(), encode_citation);
    out.push_str(",\"attachments\":");
    encode_list(out, attachments.iter(), |out, file| {
        string(out, "{", "name", &file.name);
        out.push_str(",\"uploaded\":");
        match &file.uploaded {
            Some(uploaded) => encode_uploaded(out, uploaded),
            None => out.push_str("null"),
        }
        out.push('}');
    });
    out.push_str(&format!(",\"edited_at_ms\":{edited_at_ms}"));
}

fn encode_citation(out: &mut String, citation: &v1::MessageCitation) {
    // Named one by one, so that a new field cannot be forgotten here.
    let v1::MessageCitation {
        id,
        source_item_id,
        quoted_text,
        comment,
        start_offset,
        end_offset,
        prefix,
        suffix,
    } = citation;
    string(out, "{", "id", id);
    string(out, ",", "source_item_id", source_item_id);
    string(out, ",", "quoted_text", quoted_text);
    string(out, ",", "comment", comment);
    string(out, ",", "prefix", prefix);
    string(out, ",", "suffix", suffix);
    out.push_str(&format!(
        ",\"start_offset\":{start_offset},\"end_offset\":{end_offset}}}"
    ));
}

fn encode_uploaded(out: &mut String, uploaded: &v1::Attachment) {
    let v1::Attachment {
        id,
        media_type,
        byte_size,
        sha256,
        name,
        width,
        height,
        artifact,
    } = uploaded;
    string(out, "{", "id", id);
    string(out, ",", "media_type", media_type);
    string(out, ",", "sha256", sha256);
    string(out, ",", "name", name);
    out.push_str(&format!(",\"byte_size\":{byte_size}"));
    for (key, side) in [("width", width), ("height", height)] {
        let side = side.map_or_else(|| "null".to_owned(), |side| side.to_string());
        out.push_str(&format!(",\"{key}\":{side}"));
    }
    out.push_str(",\"artifact\":");
    match artifact {
        Some(v1::Ref {
            kind,
            id,
            revision,
            environment_id,
        }) => {
            string(out, "{", "kind", kind);
            string(out, ",", "id", id);
            string(out, ",", "environment_id", environment_id);
            out.push_str(&format!(",\"revision\":{revision}}}"));
        }
        None => out.push_str("null"),
    }
    out.push('}');
}

fn string(out: &mut String, before: &str, key: &str, value: &str) {
    out.push_str(before);
    out.push_str(&escape_string(key));
    out.push(':');
    out.push_str(&escape_string(value));
}

fn encode_list<T>(
    out: &mut String,
    items: impl Iterator<Item = T>,
    encode_item: impl Fn(&mut String, T),
) {
    out.push('[');
    for (idx, item) in items.enumerate() {
        if idx > 0 {
            out.push(',');
        }
        encode_item(out, item);
    }
    out.push(']');
}

pub(super) fn decode(scope: &mut Fields, state: &mut LocalState) -> Result<(), String> {
    for item in take_required(scope, "drafts")? {
        let mut draft = take_object(item, "draft entry")?;
        let thread_id = take_nonempty_string(&mut draft, "thread_id")?;
        let content = decode_content(&mut draft)?;
        if state.drafts.insert(thread_id.clone(), content).is_some() {
            return Err(format!("duplicate draft `{thread_id}`"));
        }
    }
    state.sending = decode_messages(scope, "sending")?;
    state.handed_over = decode_messages(scope, "handed_over")?;
    let mut sending = state.sending.keys();
    match sending.find(|id| state.handed_over.contains_key(*id)) {
        Some(id) => Err(format!("message `{id}` is both sending and handed over")),
        None => Ok(()),
    }
}

/// A scope without `key` was written before drafts were stored.
fn take_required(scope: &mut Fields, key: &str) -> Result<Vec<Value>, String> {
    if scope.iter().any(|(known, _)| known == key) {
        take_array(scope, key)
    } else {
        Err(OLDER_BUILD.to_owned())
    }
}

fn decode_messages(scope: &mut Fields, key: &str) -> Result<BTreeMap<String, HeldMessage>, String> {
    let mut messages = BTreeMap::new();
    for item in take_required(scope, key)? {
        let mut fields = take_object(item, "message entry")?;
        let request_id = take_nonempty_string(&mut fields, "request_id")?;
        let message = HeldMessage {
            request_id: request_id.clone(),
            thread_id: take_nonempty_string(&mut fields, "thread_id")?,
            content: decode_content(&mut fields)?,
        };
        if messages.insert(request_id.clone(), message).is_some() {
            return Err(format!("duplicate message `{request_id}` in `{key}`"));
        }
    }
    Ok(messages)
}

fn decode_content(fields: &mut Fields) -> Result<DraftContent, String> {
    let citations = take_array(fields, "citations")?.into_iter();
    let attachments = take_array(fields, "attachments")?.into_iter();
    Ok(DraftContent {
        text: take_string(fields, "text")?,
        citations: citations.map(decode_citation).collect::<Result<_, _>>()?,
        attachments: attachments
            .map(decode_attachment)
            .collect::<Result<_, _>>()?,
        edited_at_ms: take_i64(fields, "edited_at_ms")?,
    })
}

fn decode_citation(value: Value) -> Result<v1::MessageCitation, String> {
    let mut fields = take_object(value, "citation")?;
    Ok(v1::MessageCitation {
        id: take_string(&mut fields, "id")?,
        source_item_id: take_string(&mut fields, "source_item_id")?,
        quoted_text: take_string(&mut fields, "quoted_text")?,
        comment: take_string(&mut fields, "comment")?,
        start_offset: take_u32(&mut fields, "start_offset")?,
        end_offset: take_u32(&mut fields, "end_offset")?,
        prefix: take_string(&mut fields, "prefix")?,
        suffix: take_string(&mut fields, "suffix")?,
    })
}

fn decode_attachment(value: Value) -> Result<DraftAttachment, String> {
    let mut fields = take_object(value, "attachment")?;
    Ok(DraftAttachment {
        name: take_string(&mut fields, "name")?,
        uploaded: match take_field(&mut fields, "uploaded")? {
            Value::Null => None,
            uploaded => Some(decode_uploaded(uploaded)?),
        },
    })
}

fn decode_uploaded(value: Value) -> Result<v1::Attachment, String> {
    let mut fields = take_object(value, "uploaded attachment")?;
    Ok(v1::Attachment {
        id: take_string(&mut fields, "id")?,
        media_type: take_string(&mut fields, "media_type")?,
        byte_size: take_u64(&mut fields, "byte_size")?,
        sha256: take_string(&mut fields, "sha256")?,
        name: take_string(&mut fields, "name")?,
        width: take_side(&mut fields, "width")?,
        height: take_side(&mut fields, "height")?,
        artifact: match take_field(&mut fields, "artifact")? {
            Value::Null => None,
            artifact => Some(decode_ref(artifact)?),
        },
    })
}

fn decode_ref(value: Value) -> Result<v1::Ref, String> {
    let mut fields = take_object(value, "artifact reference")?;
    Ok(v1::Ref {
        kind: take_string(&mut fields, "kind")?,
        id: take_string(&mut fields, "id")?,
        revision: take_u64(&mut fields, "revision")?,
        environment_id: take_string(&mut fields, "environment_id")?,
    })
}

fn take_side(fields: &mut Fields, key: &str) -> Result<Option<u32>, String> {
    if let Some(at) = fields
        .iter()
        .position(|(known, value)| known == key && *value == Value::Null)
    {
        fields.remove(at);
        return Ok(None);
    }
    take_u32(fields, key).map(Some)
}

fn take_i64(fields: &mut Fields, key: &str) -> Result<i64, String> {
    match take_field(fields, key)? {
        Value::Number(n) => n
            .parse()
            .map_err(|_| format!("field `{key}` is not a whole number in range")),
        _ => Err(format!("field `{key}` is not a number")),
    }
}

#[cfg(test)]
mod tests;
