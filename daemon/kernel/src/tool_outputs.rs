//! Tool calls of an attempt and their stored outputs: a call's identity, how it opens and finishes, and how an ended attempt closes its calls.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::error::DaemonError;
use crate::state::ActiveAttempt;
use crate::storage::Tx;
use crate::transcript::Transcripts;

mod limits;
mod read;
mod text;

use limits::{CAPS, Caps};
pub use read::{FoundOutput, OutputBody, find_output};
pub use text::stored_output;

/// What every call identity starts with.
pub const IDENTITY_PREFIX: &str = "tool-output-";

const IDENTITY_HEX: usize = 32;

const OPEN_CALLS: &str = "SELECT item_id, artifact_id FROM tool_outputs
    WHERE intent_key = ?1 AND turn_generation = ?2 AND state = 'open' ORDER BY call_id";

const END_CALLS: &str = "UPDATE tool_outputs
    SET ended = 1, state = CASE state WHEN 'open' THEN 'ambiguous' ELSE state END
    WHERE intent_key = ?1 AND turn_generation = ?2 AND (ended = 0 OR state = 'open')";

const FIND_CALL: &str = "SELECT item_id, state = 'open' FROM tool_outputs
    WHERE intent_key = ?1 AND turn_generation = ?2 AND call_id = ?3";

const INSERT_CALL: &str = "INSERT INTO tool_outputs
    (intent_key, turn_generation, call_id, item_id, thread_id, artifact_id, state, created_at_ms)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7)";

const FINISH_CALL: &str =
    "UPDATE tool_outputs SET state = ?4, sha256 = ?5, size_bytes = ?6, body = ?7
    WHERE intent_key = ?1 AND turn_generation = ?2 AND call_id = ?3";

/// Which call of which attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallKey<'a> {
    pub intent_key: &'a str,
    pub turn_generation: u64,
    pub call_id: &'a str,
}

impl CallKey<'_> {
    fn identity(&self) -> String {
        call_identity(self.intent_key, self.turn_generation, self.call_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallOpened {
    /// The caller puts the transcript row as pending, with this identity.
    New { identity: String },
    /// The call is already in the transcript; the caller writes nothing.
    Replay,
    /// No row was free to track the call; the caller puts its transcript row as ambiguous at once, with this identity.
    Untracked { identity: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallFinished {
    Finished,
    /// The call had already ended, or its row was removed; nothing changed.
    Repeated,
    /// No such call was ever opened; nothing changed.
    Unknown,
}

/// The id a call has as `tool_outputs.artifact_id` and as its transcript row's `detail_ref`.
pub fn call_identity(intent_key: &str, turn_generation: u64, call_id: &str) -> String {
    let mut hasher = Sha256::new();
    let generation = turn_generation.to_be_bytes();
    for field in [intent_key.as_bytes(), &generation, call_id.as_bytes()] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    let digest = hex::encode(hasher.finalize());
    format!("{IDENTITY_PREFIX}{}", &digest[..IDENTITY_HEX])
}

/// Runs before the transcript row `item_id` is put; the caller puts it in the same transaction with `detail_ref` = identity, kind `tool_call`. After an error the caller must roll back.
pub fn open_call(
    tx: &mut Tx<'_>,
    key: CallKey<'_>,
    item_id: &str,
    thread_id: &str,
) -> Result<CallOpened, DaemonError> {
    open_within(tx, &CAPS, key, item_id, thread_id)
}

/// Redacts, cuts and stores the body and rewrites the call's transcript row: next revision, outcome, at most one attachment. After an error the caller must roll back.
pub fn finish_call(
    tx: &mut Tx<'_>,
    key: CallKey<'_>,
    succeeded: bool,
    output: &str,
) -> Result<CallFinished, DaemonError> {
    finish_within(tx, &CAPS, key, succeeded, output)
}

fn open_within(
    tx: &mut Tx<'_>,
    caps: &Caps,
    key: CallKey<'_>,
    item_id: &str,
    thread_id: &str,
) -> Result<CallOpened, DaemonError> {
    let (sql, identity) = (tx.sql, key.identity());
    let generation = stored_generation(key.turn_generation)?;
    if find_call(tx, key, generation)?.is_some()
        || !call_rows(tx.transcripts(), &identity)?.is_empty()
    {
        return Ok(CallOpened::Replay);
    }
    if !limits::admit_row(sql, caps)? {
        tracing::warn!(
            code = "tool_call_not_tracked", intent_key = %key.intent_key, %identity, %thread_id, rows = caps.rows,
            "every tracked tool call is still open; this one is recorded as ambiguous and its output will not be kept"
        );
        return Ok(CallOpened::Untracked { identity });
    }
    sql.prepare_cached(INSERT_CALL)?.execute(params![
        key.intent_key,
        generation,
        key.call_id,
        item_id,
        thread_id,
        identity,
        tx.now.timestamp_millis(),
    ])?;
    Ok(CallOpened::New { identity })
}

fn finish_within(
    tx: &mut Tx<'_>,
    caps: &Caps,
    key: CallKey<'_>,
    succeeded: bool,
    output: &str,
) -> Result<CallFinished, DaemonError> {
    let (sql, identity) = (tx.sql, key.identity());
    let generation = stored_generation(key.turn_generation)?;
    let open = match find_call(tx, key, generation)? {
        Some((item_id, true)) => Some(item_id),
        Some((_, false)) => None,
        None if call_rows(tx.transcripts(), &identity)?.is_empty() => {
            tracing::warn!(
                code = "tool_result_without_call", intent_key = %key.intent_key, call_id = %key.call_id, %identity,
                "a tool result names a call that was never recorded; it is dropped"
            );
            return Ok(CallFinished::Unknown);
        }
        None => None,
    };
    let Some(item_id) = open else {
        tracing::warn!(
            code = "tool_result_repeated", intent_key = %key.intent_key, %identity,
            "a tool result for a call that already ended changes nothing"
        );
        return Ok(CallFinished::Repeated);
    };
    let (state, outcome) = match succeeded {
        true => ("succeeded", v1::ToolOutcome::Succeeded),
        false => ("failed", v1::ToolOutcome::Failed),
    };
    let item = tx.transcripts().get(&item_id);
    let item = match item.and_then(|item| rewritten(item, &item_id, &identity, outcome)) {
        Ok(item) => Some(item),
        Err(error @ DaemonError::Corrupt(_)) => {
            tracing::error!(
                code = "tool_result_row_corrupt", intent_key = %key.intent_key, %item_id, %identity, %error,
                "a finished tool call keeps its transcript row, which is corrupt; its output is not stored"
            );
            None
        }
        Err(error) => return Err(error),
    };
    let body = stored_output(output);
    let stored = match (&item, body.is_empty()) {
        (Some(_), false) => limits::admit_body(sql, caps, body.len())?,
        _ => false,
    };
    if item.is_some() && !stored && !body.is_empty() {
        tracing::warn!(
            code = "tool_output_not_stored", intent_key = %key.intent_key, %identity, bytes = body.len(),
            "no room could be made for a tool output; only its outcome is recorded"
        );
    }
    let body = stored.then_some(body.as_bytes());
    let sha256 = body.map(|body| hex::encode(Sha256::digest(body)));
    let size = body.map_or(0, <[u8]>::len);
    sql.prepare_cached(FINISH_CALL)?.execute(params![
        key.intent_key,
        generation,
        key.call_id,
        state,
        sha256,
        size as i64,
        body,
    ])?;
    if let Some(mut item) = item {
        item.attachments = sha256
            .map(|sha256| v1::Attachment {
                id: identity.clone(),
                media_type: "text/plain".into(),
                byte_size: size as u64,
                sha256,
                name: "output.txt".into(),
                artifact: Some(tx.make_ref("artifact", &identity, 1)),
                ..Default::default()
            })
            .into_iter()
            .collect();
        tx.put(item);
    }
    Ok(CallFinished::Finished)
}

/// The call's transcript row id and whether it is open, or `None` when no row tracks it.
fn find_call(
    tx: &Tx<'_>,
    key: CallKey<'_>,
    generation: i64,
) -> Result<Option<(String, bool)>, DaemonError> {
    let mut stmt = tx.sql.prepare_cached(FIND_CALL)?;
    let found = stmt
        .query_row((key.intent_key, generation, key.call_id), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    Ok(found)
}

/// The transcript rows that are the call itself; an attachment elsewhere may name the same id.
fn call_rows(
    transcripts: Transcripts<'_>,
    identity: &str,
) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
    let mut rows = transcripts.artifact_candidates(identity)?;
    rows.retain(|item| matches!(&item.body, Some(Body::Tool(tool)) if names(tool, identity)));
    Ok(rows)
}

fn names(tool: &v1::ToolSummary, identity: &str) -> bool {
    tool.detail_ref.as_ref().is_some_and(|r| r.id == identity)
}

fn stored_generation(generation: u64) -> Result<i64, DaemonError> {
    i64::try_from(generation).map_err(|_| {
        DaemonError::Invalid(format!("turn generation {generation} exceeds {}", i64::MAX))
    })
}

/// Ends every call of a cleared `attempt`, open ones as ambiguous; a storage failure rolls back the open savepoint, or else the tx. A corrupt transcript row is logged and left as it is, or its attempt could never be cleared.
pub fn finalize_attempt<'a>(tx: &mut Tx<'_>, attempt: impl Into<Option<&'a ActiveAttempt>>) {
    let Some(attempt) = attempt.into() else {
        return;
    };
    if let Err(error) = end_calls(tx, attempt) {
        tx.fail_row("tool_outputs", &attempt.intent_key, error);
    }
}

fn end_calls(tx: &mut Tx<'_>, attempt: &ActiveAttempt) -> Result<(), DaemonError> {
    let generation = stored_generation(attempt.turn_generation)?;
    let key = (&attempt.intent_key, generation);
    let open: Vec<(String, String)> = tx
        .sql
        .prepare_cached(OPEN_CALLS)?
        .query_map(key, |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (item_id, identity) in open {
        let item = tx.transcripts().get(&item_id);
        match item.and_then(|item| rewritten(item, &item_id, &identity, v1::ToolOutcome::Ambiguous))
        {
            Ok(item) => tx.put(item),
            Err(error @ DaemonError::Corrupt(_)) => tracing::error!(
                intent_key = %attempt.intent_key, generation, %item_id, %identity, %error,
                "an ended tool call keeps its transcript row, which is corrupt"
            ),
            Err(error) => return Err(error),
        }
    }
    tx.sql.prepare_cached(END_CALLS)?.execute(key)?;
    Ok(())
}

/// The next revision of an open call's transcript row with its `outcome`, `Corrupt` unless the row carries the call's identity.
fn rewritten(
    item: Option<v1::TranscriptItem>,
    item_id: &str,
    identity: &str,
    outcome: v1::ToolOutcome,
) -> Result<v1::TranscriptItem, DaemonError> {
    let corrupt = |reason: &str| {
        DaemonError::Corrupt(format!("transcript {item_id} of open {identity}: {reason}"))
    };
    let mut item = item.ok_or_else(|| corrupt("missing"))?;
    let Some(Body::Tool(tool)) = item.body.as_mut() else {
        return Err(corrupt("not a tool call"));
    };
    if !names(tool, identity) {
        return Err(corrupt("names another call"));
    }
    tool.outcome = Some(outcome as i32);
    let reference = item.r#ref.as_mut();
    reference.ok_or_else(|| corrupt("has no ref"))?.revision += 1;
    Ok(item)
}

#[cfg(test)]
mod call_tests;
#[cfg(test)]
mod limit_tests;
#[cfg(test)]
mod tests;
