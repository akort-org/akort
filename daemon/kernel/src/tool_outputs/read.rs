//! Finding a call's output by its identity, also after the row that held it was removed.

use rusqlite::{Connection, OptionalExtension};

use super::call_rows;
use crate::error::DaemonError;
use crate::transcript::Transcripts;

const FIND_OUTPUT: &str = "SELECT thread_id, sha256, body FROM tool_outputs WHERE artifact_id = ?1";

/// A known call's output; a caller must be allowed to read `thread_id` before it learns anything of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundOutput {
    pub thread_id: String,
    pub body: OutputBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputBody {
    Stored {
        bytes: Vec<u8>,
        sha256: String,
    },
    /// It was stored once and removed to save space.
    Removed,
    /// The call is open, ended without output, or its output was never stored.
    Absent,
}

/// The output of the call with this identity, or `None` when no call has it.
pub fn find_output(sql: &Connection, identity: &str) -> Result<Option<FoundOutput>, DaemonError> {
    type Stored = (String, Option<String>, Option<Vec<u8>>);
    let row: Option<Stored> = sql
        .prepare_cached(FIND_OUTPUT)?
        .query_row([identity], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    if let Some((thread_id, sha256, body)) = row {
        let body = match (sha256, body) {
            (Some(sha256), Some(bytes)) => OutputBody::Stored { bytes, sha256 },
            (Some(_), None) => OutputBody::Removed,
            (None, None) => OutputBody::Absent,
            (None, Some(_)) => {
                let reason = format!("{identity} has a body without a digest");
                return Err(DaemonError::Corrupt(reason));
            }
        };
        return Ok(Some(FoundOutput { thread_id, body }));
    }
    let call = call_rows(Transcripts::new(sql), identity)?
        .into_iter()
        .next();
    Ok(call.map(|item| FoundOutput {
        body: match item.attachments.is_empty() {
            true => OutputBody::Absent,
            false => OutputBody::Removed,
        },
        thread_id: item.thread_id,
    }))
}
