//! The last words of an agent, safe to show to another one.

use std::ops::ControlFlow;

use akort_daemon_kernel::redact::{is_bearer_char, redact_bearers};
use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use prost::Message;

use crate::error::Rejection;
use crate::storage::Tx;
use crate::transcript::{Order, unreadable};

const MAX_ROWS: usize = 256;
const MAX_READ_BYTES: usize = 64 * 1024;
pub(super) const MAX_STORED_BYTES: usize = 32 * 1024;

/// What `agent_id` wrote after its last tool call in `turn_id`, bearers redacted, at most its last
/// [`MAX_STORED_BYTES`]. Only redacted text is ever cut, so no cut can expose part of a bearer.
pub(super) fn last_words(
    tx: &Tx,
    agent_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<String, Rejection> {
    if turn_id.is_empty() {
        return Ok(String::new());
    }
    let (mut texts, limited) = newest_first(tx, agent_id, thread_id, turn_id)?;
    texts.reverse();
    let joined = texts.concat();
    // Behind a limit the text may begin inside a bearer whose prefix was not read.
    let whole = match limited {
        true => joined.trim_start_matches(is_bearer_char),
        false => joined.as_str(),
    };
    let redacted = redact_bearers(whole);
    let start = redacted.len().saturating_sub(MAX_STORED_BYTES);
    Ok(redacted[redacted.ceil_char_boundary(start)..].to_owned())
}

/// The agent's text rows of the turn, newest first, and whether a limit ended the walk. Rows of others and markers
/// between them are passed over: they do not end the stream a bearer may run across.
fn newest_first(
    tx: &Tx,
    agent_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<(Vec<String>, bool), Rejection> {
    let mut texts: Vec<String> = Vec::new();
    let (mut rows, mut bytes, mut limited) = (0, 0, false);
    let newest = (i64::MAX as u64, String::new());
    tx.transcripts()
        .walk_bodies(thread_id, newest, Order::Descending, &mut |body| {
            if rows == MAX_ROWS {
                limited = true;
                return Ok(ControlFlow::Break(()));
            }
            rows += 1;
            let item = v1::TranscriptItem::decode(body)?;
            match item.body {
                Some(Body::Marker(_)) => {}
                Some(Body::Text(segment)) if segment.author_id != agent_id => {}
                Some(Body::Text(segment)) if item.turn_id == turn_id => {
                    if !texts.is_empty() && bytes + segment.text.len() > MAX_READ_BYTES {
                        limited = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    bytes += segment.text.len();
                    texts.push(segment.text);
                }
                _ => return Ok(ControlFlow::Break(())),
            }
            Ok(ControlFlow::Continue(()))
        })
        .map_err(unreadable)?;
    Ok((texts, limited))
}
