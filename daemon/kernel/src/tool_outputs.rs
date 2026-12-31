//! Tool calls of an attempt and their stored outputs: a call's identity, and how an ended attempt closes its calls.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use sha2::{Digest, Sha256};

use crate::error::DaemonError;
use crate::state::ActiveAttempt;
use crate::storage::Tx;

/// What every call identity starts with.
pub const IDENTITY_PREFIX: &str = "tool-output-";

const IDENTITY_HEX: usize = 32;

const OPEN_CALLS: &str = "SELECT item_id, artifact_id FROM tool_outputs
    WHERE intent_key = ?1 AND turn_generation = ?2 AND state = 'open' ORDER BY call_id";

const END_CALLS: &str = "UPDATE tool_outputs
    SET ended = 1, state = CASE state WHEN 'open' THEN 'ambiguous' ELSE state END
    WHERE intent_key = ?1 AND turn_generation = ?2 AND (ended = 0 OR state = 'open')";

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
    let generation = i64::try_from(attempt.turn_generation).map_err(|_| {
        let generation = attempt.turn_generation;
        DaemonError::Invalid(format!("turn generation {generation} exceeds {}", i64::MAX))
    })?;
    let key = (&attempt.intent_key, generation);
    let open: Vec<(String, String)> = tx
        .sql
        .prepare_cached(OPEN_CALLS)?
        .query_map(key, |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (item_id, identity) in open {
        let item = tx.transcripts().get(&item_id);
        match item.and_then(|item| ambiguous(item, &item_id, &identity)) {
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

/// The next revision of an open call's transcript row, `Corrupt` unless the row carries the call's identity.
fn ambiguous(
    item: Option<v1::TranscriptItem>,
    item_id: &str,
    identity: &str,
) -> Result<v1::TranscriptItem, DaemonError> {
    let corrupt = |reason: &str| {
        DaemonError::Corrupt(format!("transcript {item_id} of open {identity}: {reason}"))
    };
    let mut item = item.ok_or_else(|| corrupt("missing"))?;
    let Some(Body::Tool(tool)) = item.body.as_mut() else {
        return Err(corrupt("not a tool call"));
    };
    if tool.detail_ref.as_ref().is_none_or(|r| r.id != identity) {
        return Err(corrupt("names another call"));
    }
    tool.outcome = Some(v1::ToolOutcome::Ambiguous as i32);
    let reference = item.r#ref.as_mut();
    reference.ok_or_else(|| corrupt("has no ref"))?.revision += 1;
    Ok(item)
}

#[cfg(test)]
mod tests;
