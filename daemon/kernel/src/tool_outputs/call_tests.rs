//! How a call opens and finishes, and what its transcript row then says.

use super::*;
use crate::state::{AttemptKey, AttemptKind, AttemptPhase, DaemonState, ref_id};
use crate::transcript::test_support::{detached, row};

pub(super) const THREAD: &str = "t";

pub(super) fn key<'a>(intent_key: &'a str, turn_generation: u64, call_id: &'a str) -> CallKey<'a> {
    CallKey {
        intent_key,
        turn_generation,
        call_id,
    }
}

pub(super) fn item_id(key: CallKey<'_>) -> String {
    format!(
        "transcript-{}-{}-{}",
        key.intent_key, key.turn_generation, key.call_id
    )
}

pub(super) fn attempt(intent_key: &str, turn_generation: u64) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: intent_key.into(),
        turn_id: "turn-1".into(),
        turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation: 1,
        phase: AttemptPhase::Reserved,
    }
}

pub(super) fn in_tx(body: impl FnOnce(&mut Tx)) {
    detached(&mut DaemonState::default(), |tx| {
        body(tx);
        Ok(())
    })
    .expect("no storage error")
    .expect("accepted");
}

/// Opens a call and puts its transcript row as the ledger does.
pub(super) fn open(tx: &mut Tx, caps: &Caps, key: CallKey<'_>) -> CallOpened {
    let id = item_id(key);
    let opened = open_within(tx, caps, key, &id, THREAD).expect("open");
    let (identity, outcome) = match &opened {
        CallOpened::New { identity } => (identity, v1::ToolOutcome::Pending),
        CallOpened::Untracked { identity } => (identity, v1::ToolOutcome::Ambiguous),
        CallOpened::Replay => return opened,
    };
    let newest = tx.transcripts().max_ordinal(THREAD).expect("newest");
    let mut item = row(&id, THREAD, newest + 1);
    item.body = Some(Body::Tool(v1::ToolSummary {
        tool_key: "bash".into(),
        summary: "ls".into(),
        outcome: Some(outcome as i32),
        detail_ref: Some(tx.make_ref("tool_call", identity, 1)),
    }));
    tx.put(item);
    opened
}

pub(super) fn finish(tx: &mut Tx, caps: &Caps, key: CallKey<'_>, output: &str) -> CallFinished {
    finish_within(tx, caps, key, true, output).expect("finish")
}

pub(super) fn item(tx: &Tx, key: CallKey<'_>) -> v1::TranscriptItem {
    let item = tx.transcripts().get(&item_id(key)).expect("readable");
    item.expect("the call's row")
}

fn tool(item: &v1::TranscriptItem) -> &v1::ToolSummary {
    match &item.body {
        Some(Body::Tool(tool)) => tool,
        other => panic!("no tool row: {other:?}"),
    }
}

fn body_of(tx: &Tx, key: CallKey<'_>) -> OutputBody {
    let found = find_output(tx.sql, &key.identity()).expect("readable");
    let found = found.expect("a known call");
    assert_eq!(found.thread_id, THREAD);
    found.body
}

#[test]
fn a_result_is_stored_and_rewrites_its_transcript_row_once() {
    in_tx(|tx| {
        let call = key("intent", 1, "call");
        let identity = call.identity();
        let opened = open_call(tx, call, &item_id(call), THREAD).expect("open");
        assert_eq!(
            opened,
            CallOpened::New {
                identity: identity.clone()
            }
        );
        // The row is there but its transcript row is not yet: the same key is a replay already.
        assert_eq!(open(tx, &CAPS, call), CallOpened::Replay);
    });
    in_tx(|tx| {
        let call = key("intent", 1, "call");
        open(tx, &CAPS, call);
        let before = item(tx, call);
        assert_eq!(body_of(tx, call), OutputBody::Absent);
        let output = "done, token akort-agent:tok-1:a1b2";
        let finished = finish_call(tx, call, true, output).expect("finish");
        assert_eq!(finished, CallFinished::Finished);

        let stored = "done, token [redacted]";
        let sha256 = hex::encode(Sha256::digest(stored));
        let after = item(tx, call);
        assert_eq!(after.r#ref.as_ref().expect("ref").revision, 2);
        assert_eq!(after.ordinal, before.ordinal);
        assert_eq!(tool(&after).detail_ref, tool(&before).detail_ref);
        assert_eq!(
            tool(&after).outcome,
            Some(v1::ToolOutcome::Succeeded as i32)
        );
        let [attachment] = after.attachments.as_slice() else {
            panic!("one attachment: {:?}", after.attachments);
        };
        assert_eq!(attachment.name, "output.txt");
        assert_eq!(attachment.media_type, "text/plain");
        assert_eq!(attachment.byte_size, stored.len() as u64);
        assert_eq!(attachment.sha256, sha256);
        let artifact = attachment.artifact.as_ref().expect("artifact");
        assert_eq!(
            (artifact.kind.as_str(), &artifact.id),
            ("artifact", &call.identity())
        );
        assert_eq!(
            body_of(tx, call),
            OutputBody::Stored {
                bytes: stored.into(),
                sha256
            }
        );

        for succeeded in [true, false] {
            let again = finish_call(tx, call, succeeded, "other").expect("finish");
            assert_eq!(again, CallFinished::Repeated);
        }
        assert_eq!(item(tx, call), after);
    });
}

#[test]
fn a_failed_call_without_output_has_no_attachment() {
    in_tx(|tx| {
        let call = key("intent", 1, "call");
        open(tx, &CAPS, call);
        let finished = finish_call(tx, call, false, "").expect("finish");
        assert_eq!(finished, CallFinished::Finished);
        let item = item(tx, call);
        assert_eq!(tool(&item).outcome, Some(v1::ToolOutcome::Failed as i32));
        assert!(item.attachments.is_empty());
        assert_eq!(body_of(tx, call), OutputBody::Absent);
    });
}

#[test]
fn a_result_without_a_call_and_one_after_the_attempt_ended_change_nothing() {
    in_tx(|tx| {
        let unknown = key("intent", 1, "never-opened");
        assert_eq!(finish(tx, &CAPS, unknown, "out"), CallFinished::Unknown);
        assert_eq!(
            find_output(tx.sql, &unknown.identity()).expect("read"),
            None
        );

        let call = key("intent", 1, "call");
        open(tx, &CAPS, call);
        finalize_attempt(tx, &attempt("intent", 1));
        let ended = item(tx, call);
        assert_eq!(
            tool(&ended).outcome,
            Some(v1::ToolOutcome::Ambiguous as i32)
        );
        assert_eq!(finish(tx, &CAPS, call, "late"), CallFinished::Repeated);
        assert_eq!(item(tx, call), ended);
        assert_eq!(body_of(tx, call), OutputBody::Absent);
    });
}

#[test]
fn an_attachment_that_names_a_call_is_not_the_call() {
    in_tx(|tx| {
        let call = key("intent", 1, "call");
        let identity = call.identity();
        let mut other = row("transcript-other", "elsewhere", 1);
        other.attachments.push(v1::Attachment {
            id: "copy".into(),
            media_type: "text/plain".into(),
            sha256: "a".repeat(64),
            artifact: Some(tx.make_ref("artifact", &identity, 1)),
            ..Default::default()
        });
        assert_eq!(ref_id(&other.r#ref), "transcript-other");
        tx.put(other);
        assert_eq!(finish(tx, &CAPS, call, "out"), CallFinished::Unknown);
        assert_eq!(find_output(tx.sql, &identity).expect("read"), None);
        assert_eq!(open(tx, &CAPS, call), CallOpened::New { identity });
    });
}

#[test]
fn a_call_whose_transcript_row_is_gone_still_finishes_without_a_body() {
    in_tx(|tx| {
        let call = key("intent", 1, "call");
        open(tx, &CAPS, call);
        tx.sql
            .execute(
                "DELETE FROM transcript_items WHERE id = ?1",
                [item_id(call)],
            )
            .expect("damage");
        assert_eq!(finish(tx, &CAPS, call, "out"), CallFinished::Finished);
        assert_eq!(body_of(tx, call), OutputBody::Absent);
        assert_eq!(finish(tx, &CAPS, call, "out"), CallFinished::Repeated);
    });
}
