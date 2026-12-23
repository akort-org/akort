//! What keeps a staged batch alive, decided inside the transaction that sweeps.

use akort_proto::v1::transcript_item::Body;

use super::*;
use crate::error::DaemonError;
use crate::state::DaemonState;
use crate::storage::run_detached;
use crate::transcript::test_support::row;

const DAY_MS: i64 = SEALED_UNCONSUMED_MS;

fn staged_ref(batch_id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: STAGED_BATCH_KIND.into(),
        id: batch_id.into(),
        ..Default::default()
    })
}

fn continued(id: &str, batch_id: &str) -> v1::TranscriptItem {
    let body = Body::Text(v1::TextSegment {
        continuation_ref: staged_ref(batch_id),
        ..Default::default()
    });
    v1::TranscriptItem {
        body: Some(body),
        ..row(id, "t", 1)
    }
}

fn queued(id: &str, batch_id: &str) -> v1::QueueItem {
    v1::QueueItem {
        r#ref: Some(v1::Ref {
            kind: "queue".into(),
            id: id.into(),
            ..Default::default()
        }),
        message_ref: staged_ref(batch_id),
        ..Default::default()
    }
}

/// One expired sealed batch or one idle unsealed chunk set, with its binding.
fn stage(tx: &mut Tx, batch_id: &str, sealed: bool) {
    let statement = if sealed {
        "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor, sealed_at_ms)
         VALUES (?1, 1, '', x'', 1, 0)"
    } else {
        "INSERT INTO staged_chunks (batch_id, ordinal, purpose, chunk, staged_at_ms)
         VALUES (?1, 0, 1, x'', 0)"
    };
    tx.sql.execute(statement, [batch_id]).expect("stage");
    let binding = StagedBinding::default();
    let bindings = &mut tx.internal().staged_bindings;
    bindings.insert(batch_id.to_owned(), binding);
}

/// Batches still stored and bound, both or neither.
fn kept(tx: &Tx) -> Vec<String> {
    let stored = batch_ids(
        tx,
        "SELECT batch_id FROM staged_batches UNION SELECT batch_id FROM staged_chunks ORDER BY 1",
        [],
    )
    .expect("batches");
    let bound: Vec<String> = tx.internal_ref().staged_bindings.keys().cloned().collect();
    assert_eq!(stored, bound);
    stored
}

fn detached(decide: impl FnOnce(&mut Tx) -> Result<(), Rejection>) {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), decide)
        .expect("run")
        .expect("accepted");
}

#[test]
fn a_reference_made_or_dropped_in_the_sweeping_transaction_decides() {
    for sealed in [true, false] {
        detached(|tx| {
            for id in ["continued", "moved", "orphan", "queued", "undone"] {
                stage(tx, id, sealed);
            }
            tx.put(continued("a", "continued"));
            tx.put(continued("b", "moved"));
            tx.put(queued("q", "queued"));
            let undone = tx.savepoint(|tx| {
                tx.put(continued("c", "undone"));
                tx.put(queued("q-2", "undone"));
                tx.remove::<v1::TranscriptItem>("a");
                Err::<(), _>(DaemonError::Invalid("undo".into()))
            });
            assert!(undone.expect("usable").is_err());
            assert_eq!(sweep_staged(tx, DAY_MS)?, 2);
            assert_eq!(kept(tx), ["continued", "moved", "queued"]);

            tx.put(continued("b", "elsewhere"));
            assert_eq!(sweep_staged(tx, DAY_MS)?, 1);
            assert_eq!(kept(tx), ["continued", "queued"]);

            tx.put(continued("c", "queued"));
            tx.remove::<v1::QueueItem>("q");
            assert_eq!(sweep_staged(tx, DAY_MS)?, 0, "a second holder keeps it");
            tx.remove::<v1::TranscriptItem>("a");
            tx.remove::<v1::TranscriptItem>("c");
            assert_eq!(sweep_staged(tx, DAY_MS)?, 2);
            assert!(kept(tx).is_empty());
            Ok(())
        });
    }
}

#[test]
fn a_dangling_reference_stops_the_sweep_before_it_deletes_anything() {
    detached(|tx| {
        stage(tx, "a-orphan", true);
        stage(tx, "b-continued", true);
        tx.put(continued("row", "b-continued"));
        tx.sql
            .execute("DELETE FROM transcript_items WHERE id = 'row'", [])
            .expect("damage");
        assert!(sweep_staged(tx, DAY_MS).is_err());
        assert_eq!(kept(tx), ["a-orphan", "b-continued"]);
        Ok(())
    });
}
