use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use rusqlite::{Connection, params};

use super::{call_identity, finalize_attempt};
use crate::error::DaemonError;
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase, DaemonState};
use crate::storage::Tx;
use crate::transcript::Transcripts;
use crate::transcript::test_support::{Stored, detached, ledger, recounted, row, seed};

const INTENT: &str = "intent-1";
const GENERATION: u64 = 7;

/// `(item_id, state, ended)` of every call, and the transcript as stored, cursors included.
type Seen = (Vec<(String, String, bool)>, Stored, Vec<v1::TranscriptItem>);

fn attempt() -> ActiveAttempt {
    ActiveAttempt {
        intent_key: INTENT.into(),
        turn_id: "turn-1".into(),
        turn_generation: GENERATION,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation: 1,
        phase: AttemptPhase::Reserved,
    }
}

fn item_id(intent: &str, generation: u64, call: &str) -> String {
    format!("transcript-{intent}-{generation}-{call}")
}

fn add_call(sql: &Connection, intent: &str, generation: u64, call: &str, state: &str) {
    let id = item_id(intent, generation, call);
    let identity = call_identity(intent, generation, call);
    let outcome = match state {
        "open" => v1::ToolOutcome::Pending,
        "succeeded" => v1::ToolOutcome::Succeeded,
        "failed" => v1::ToolOutcome::Failed,
        other => panic!("no fixture for {other}"),
    };
    let newest = Transcripts::new(sql).max_ordinal("t").expect("newest");
    let mut item = row(&id, "t", newest + 1);
    item.body = Some(Body::Tool(v1::ToolSummary {
        tool_key: "bash".into(),
        summary: "ls".into(),
        outcome: Some(outcome as i32),
        detail_ref: Some(v1::Ref {
            kind: "tool_call".into(),
            id: identity.clone(),
            revision: 1,
            environment_id: "env".into(),
        }),
    }));
    seed(sql, item);
    sql.execute(
        "INSERT INTO tool_outputs (intent_key, turn_generation, call_id, item_id, thread_id, artifact_id, state, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, 't', ?5, ?6, 1)",
        params![intent, generation as i64, call, id, identity, state],
    )
    .expect("insert a call");
}

/// Two open and two closed calls of the attempt, and one open call each of another generation and another intent.
fn add_calls(sql: &Connection) {
    add_call(sql, INTENT, GENERATION, "a", "open");
    add_call(sql, INTENT, GENERATION, "b", "open");
    add_call(sql, INTENT, GENERATION, "c", "succeeded");
    add_call(sql, INTENT, GENERATION, "d", "failed");
    add_call(sql, INTENT, GENERATION + 1, "a", "open");
    add_call(sql, "intent-2", GENERATION, "a", "open");
}

fn calls(sql: &Connection) -> Vec<(String, String, bool)> {
    sql.prepare("SELECT item_id, state, ended FROM tool_outputs ORDER BY item_id")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn seen(sql: &Connection) -> Seen {
    let items = Transcripts::new(sql).thread_range("t", 0..=u64::MAX);
    (calls(sql), recounted(sql), items.expect("items"))
}

fn in_tx(body: impl FnOnce(&mut Tx)) -> Result<(), DaemonError> {
    detached(&mut DaemonState::default(), |tx| {
        body(tx);
        Ok(())
    })
    .map(|decided| decided.expect("accepted"))
}

#[test]
fn an_identity_is_stable_and_separates_its_fields() {
    let identity = call_identity("ab", 1, "c");
    assert_eq!(identity, call_identity("ab", 1, "c"));
    let hex = identity.strip_prefix("tool-output-").expect("prefix");
    assert_eq!(hex.len(), 32);
    assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    for other in [("a", 1, "bc"), ("ab", 2, "c"), ("ab", 1, "d")] {
        assert_ne!(identity, call_identity(other.0, other.1, other.2));
    }
}

#[test]
fn finalizing_ends_only_the_calls_of_its_attempt() {
    in_tx(|tx| {
        add_calls(tx.sql);
        let before = seen(tx.sql).2;
        finalize_attempt(tx, &attempt());
        let id = |generation, call| item_id(INTENT, generation, call);
        let expected = [
            (id(GENERATION, "a"), "ambiguous", true),
            (id(GENERATION, "b"), "ambiguous", true),
            (id(GENERATION, "c"), "succeeded", true),
            (id(GENERATION, "d"), "failed", true),
            (id(GENERATION + 1, "a"), "open", false),
            (item_id("intent-2", GENERATION, "a"), "open", false),
        ];
        let expected = expected.map(|(id, state, ended)| (id, state.to_owned(), ended));
        let (calls, _, after) = seen(tx.sql);
        assert_eq!(calls, expected);

        let ambiguous = [id(GENERATION, "a"), id(GENERATION, "b")];
        let wanted: Vec<v1::TranscriptItem> = before
            .into_iter()
            .map(|mut item| {
                let reference = item.r#ref.as_mut().expect("ref");
                if ambiguous.contains(&reference.id) {
                    reference.revision += 1;
                    let Some(Body::Tool(tool)) = item.body.as_mut() else {
                        panic!("a tool row");
                    };
                    tool.outcome = Some(v1::ToolOutcome::Ambiguous as i32);
                }
                item
            })
            .collect();
        assert_eq!(after, wanted, "the detail_ref and every other field stay");
    })
    .expect("committed");
}

#[test]
fn finalizing_twice_or_without_an_attempt_changes_nothing() {
    in_tx(|tx| {
        add_calls(tx.sql);
        let untouched = seen(tx.sql);
        finalize_attempt(tx, &None::<ActiveAttempt>);
        assert_eq!(seen(tx.sql), untouched);
        let cleared = Some(attempt());
        finalize_attempt(tx, &cleared);
        let ended = seen(tx.sql);
        assert_ne!(ended, untouched);
        finalize_attempt(tx, &cleared);
        assert_eq!(seen(tx.sql), ended);
    })
    .expect("committed");
}

#[test]
fn a_rolled_back_savepoint_undoes_the_finalize() {
    in_tx(|tx| {
        add_calls(tx.sql);
        let before = seen(tx.sql);
        let undone = tx.savepoint(|tx| {
            finalize_attempt(tx, &attempt());
            assert_ne!(seen(tx.sql), before);
            Err::<(), _>(DaemonError::Invalid("undo".into()))
        });
        assert!(undone.expect("usable").is_err());
        assert_eq!(seen(tx.sql), before);
    })
    .expect("committed");
}

#[test]
fn a_refused_write_rolls_back_its_savepoint_or_the_whole_tx() {
    const REFUSE: &str = "CREATE TRIGGER refuse BEFORE UPDATE ON tool_outputs
        BEGIN SELECT RAISE(ABORT, 'update refused'); END;";
    in_tx(|tx| {
        add_calls(tx.sql);
        tx.sql.execute_batch(REFUSE).expect("trigger");
        let before = seen(tx.sql);
        let refused = tx.savepoint(|tx| {
            finalize_attempt(tx, &attempt());
            Ok::<_, DaemonError>(())
        });
        let error = refused.expect("usable").expect_err("refused").to_string();
        assert!(error.contains("update refused"), "{error}");
        assert_eq!(seen(tx.sql), before);
    })
    .expect("the outer tx goes on");

    let error = in_tx(|tx| {
        add_calls(tx.sql);
        tx.sql.execute_batch(REFUSE).expect("trigger");
        finalize_attempt(tx, &attempt());
    });
    let error = error.expect_err("the tx aborts").to_string();
    assert!(error.contains("update refused"), "{error}");
}

#[test]
fn a_corrupt_transcript_row_is_left_alone_and_every_call_still_ends() {
    let (a, b) = (
        item_id(INTENT, GENERATION, "a"),
        item_id(INTENT, GENERATION, "b"),
    );
    let other = call_identity(INTENT, GENERATION, "other");
    let damages = [
        format!("DELETE FROM transcript_items WHERE id = '{a}'"),
        format!("UPDATE tool_outputs SET artifact_id = '{other}' WHERE item_id = '{a}'"),
    ];
    for damage in damages {
        in_tx(|tx| {
            add_call(tx.sql, INTENT, GENERATION, "a", "open");
            add_call(tx.sql, INTENT, GENERATION, "b", "open");
            tx.sql.execute_batch(&damage).expect("damage");
            let stored = |tx: &Tx, id: &str| Transcripts::new(tx.sql).get(id).expect("readable");
            let (corrupt, sound) = (stored(tx, &a), stored(tx, &b));
            finalize_attempt(tx, &attempt());
            let ended = [&a, &b].map(|id| (id.clone(), "ambiguous".to_owned(), true));
            assert_eq!(calls(tx.sql), ended, "{damage}");
            assert_eq!(stored(tx, &a), corrupt, "{damage}");
            assert_ne!(stored(tx, &b), sound, "the sound row is rewritten");
        })
        .expect("the attempt can be cleared");
    }
}

fn refused(sql: &Connection, statement: &str, reason: &str) {
    let error = sql.execute(statement, []).expect_err(statement).to_string();
    assert!(error.contains(reason), "{statement}: {error}");
}

#[test]
fn the_totals_refuse_anything_past_their_caps() {
    let sql = ledger();
    for (column, cap) in [("body_bytes", 512 * 1024 * 1024), ("row_count", 200_000)] {
        let set = |value: i64| format!("UPDATE tool_output_totals SET {column} = {value}");
        assert_eq!(sql.execute(&set(cap), []).expect("at the cap"), 1);
        refused(&sql, &set(cap + 1), "CHECK constraint failed");
        refused(&sql, &set(-1), "CHECK constraint failed");
    }
    let second = "INSERT INTO tool_output_totals VALUES (2, 0, 0)";
    refused(&sql, second, "CHECK constraint failed");
}

#[test]
fn a_client_key_switch_needs_a_new_generation_and_a_reference() {
    const BUMP: &str = "an account binding change must bump its generation";
    let sql = ledger();
    sql.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
           refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('p', 'claude', 'p', 'cliproxy', 0, 'cliproxy', 'http://127.0.0.1:8317', 'vault:key', 1, 1)",
        [],
    )
    .expect("insert a proxy account");
    let set = |changes: &str| format!("UPDATE account_sources SET {changes}");
    let apply = |changes: &str| assert_eq!(sql.execute(&set(changes), []).expect(changes), 1);

    refused(&sql, &set("client_secret_ref = 'vault:a'"), BUMP);
    apply("client_secret_ref = 'vault:a', generation = generation + 1");
    refused(&sql, &set("client_secret_ref = 'vault:b'"), BUMP);
    refused(&sql, &set("client_secret_ref = NULL"), BUMP);
    apply("client_secret_ref = 'vault:a', priority = 1");
    for raw in ["sk-raw", "vault:", "keychain:", ""] {
        let raw = format!("client_secret_ref = '{raw}', generation = generation + 1");
        refused(&sql, &set(&raw), "account_sources_client_secret_ref");
    }
    let epochs: (i64, Option<i64>) = sql
        .query_row(
            "SELECT credential_epoch, rejected_epoch FROM account_sources",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("epochs");
    assert_eq!(epochs, (1, None));
}
