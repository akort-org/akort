//! Tool calls and results in the tick transaction: a call opens its row, a result finishes it, and an ended attempt leaves none open.

use akort_daemon_kernel::tool_outputs::{self, CallFinished, CallKey, CallOpened};
use akort_proto::v1;

use super::TurnAttempt;
use crate::error::{DaemonError, Rejection, issue};
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};
use crate::storage::Tx;

fn key<'a>(attempt: &'a TurnAttempt, call_id: &'a str) -> CallKey<'a> {
    CallKey {
        intent_key: &attempt.intent_key,
        turn_generation: attempt.turn_generation,
        call_id,
    }
}

/// The `detail_ref` and first outcome of the call's new row `item_id`; `None` for a replayed call, which writes nothing. A call without an id is always a new row: nothing tells two of them apart, and no result can find it.
pub(crate) fn open_in_tx(
    tx: &mut Tx,
    attempt: &TurnAttempt,
    call_id: &str,
    item_id: &str,
    thread_id: &str,
) -> Result<Option<(Option<v1::Ref>, v1::ToolOutcome)>, Rejection> {
    if call_id.is_empty() {
        tracing::warn!(
            code = "tool_call_without_id",
            ?attempt,
            item_id,
            "the provider gave a tool call no id; its outcome and output cannot be recorded"
        );
        return Ok(Some((None, v1::ToolOutcome::Ambiguous)));
    }
    let opened = tool_outputs::open_call(tx, key(attempt, call_id), item_id, thread_id)
        .map_err(|error| refused(attempt, call_id, error))?;
    let (identity, outcome) = match opened {
        CallOpened::New { identity } => (identity, v1::ToolOutcome::Pending),
        CallOpened::Untracked { identity } => (identity, v1::ToolOutcome::Ambiguous),
        CallOpened::Replay => {
            tracing::debug!(?attempt, call_id, "replayed tool call; already written");
            return Ok(None);
        }
    };
    Ok(Some((
        Some(tx.make_ref("tool_call", &identity, 1)),
        outcome,
    )))
}

/// Whether the result rewrote its call's row; a repeated or unknown one changes nothing.
pub(crate) fn finish_in_tx(
    tx: &mut Tx,
    attempt: &TurnAttempt,
    call_id: &str,
    succeeded: bool,
    output: &str,
) -> Result<bool, Rejection> {
    let finished = tool_outputs::finish_call(tx, key(attempt, call_id), succeeded, output)
        .map_err(|error| refused(attempt, call_id, error))?;
    Ok(match finished {
        CallFinished::Finished => true,
        CallFinished::Repeated | CallFinished::Unknown => false,
    })
}

/// Closes the calls of an attempt that gets no more output, also one that is held or was cleared before its last slice.
pub(super) fn end_in_tx(tx: &mut Tx, attempt: &TurnAttempt, pin_generation: u64) {
    let ended = ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 0,
        session_bind_token: String::new(),
        pin_generation,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    };
    tool_outputs::finalize_attempt(tx, &ended);
}

/// Fails the attempt's savepoint, keeping the storage error in the log.
fn refused(attempt: &TurnAttempt, call_id: &str, error: DaemonError) -> Rejection {
    tracing::error!(
        code = "tool_call_not_written", ?attempt, call_id, %error,
        "a tool call or result could not be written; its attempt's tick rolls back"
    );
    match error {
        DaemonError::Rejected(rejection) => rejection,
        _ => issue(v1::IssueCode::Unsupported),
    }
}
