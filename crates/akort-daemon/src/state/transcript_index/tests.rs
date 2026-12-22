use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;

use super::IndexedTranscriptTable;
use crate::error::{DaemonError, issue};
use crate::state::DaemonState;
use crate::storage::{Tx, run_detached};

thread_local! {
    static LOOKUPS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn count_lookup() {
    LOOKUPS.set(LOOKUPS.get() + 1);
}

/// Rows `thread_range` iterators looked up on this thread while `body` ran.
pub(crate) fn lookups<R>(body: impl FnOnce() -> R) -> (R, usize) {
    let before = LOOKUPS.get();
    let result = body();
    (result, LOOKUPS.get() - before)
}

/// Deterministic xorshift generator.
pub(crate) struct Rng(pub u64);

impl Rng {
    pub(crate) fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

pub(crate) fn row(id: &str, thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.into(),
            revision: 1,
            environment_id: "env".into(),
        }),
        thread_id: thread_id.into(),
        ordinal,
        ..Default::default()
    }
}

fn recount(table: &IndexedTranscriptTable) -> BTreeMap<String, BTreeSet<(u64, String)>> {
    let mut expected: BTreeMap<String, BTreeSet<(u64, String)>> = BTreeMap::new();
    for (id, item) in table.iter() {
        expected
            .entry(item.thread_id.clone())
            .or_default()
            .insert((item.ordinal, id.clone()));
    }
    expected
}

fn assert_exact(table: &IndexedTranscriptTable) {
    let expected = recount(table);
    assert_eq!(table.by_thread, expected);
    for (thread, keys) in &expected {
        let max = keys.iter().map(|(ordinal, _)| *ordinal).max();
        assert_eq!(Some(table.max_ordinal(thread)), max);
        assert_eq!(table.thread_len(thread), keys.len());
        let ids: Vec<_> = table
            .thread_rows(thread)
            .map(|item| (item.ordinal, crate::state::ref_id(&item.r#ref)))
            .collect();
        assert!(ids.iter().eq(keys.iter()));
    }
}

fn next(tx: &Tx, thread_id: &str) -> u64 {
    tx.state().tables.transcript.max_ordinal(thread_id) + 1
}

#[test]
fn random_inserts_edits_and_removes_match_a_full_recount() {
    let mut table = IndexedTranscriptTable::default();
    let mut model: BTreeMap<String, v1::TranscriptItem> = BTreeMap::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..4_000 {
        let id = format!("t-{}", rng.below(60));
        if rng.below(3) == 0 {
            assert_eq!(table.remove(&id), model.remove(&id));
        } else {
            let thread = ["", "a", "b", "c"][rng.below(4) as usize];
            let item = row(&id, thread, rng.below(12));
            assert_eq!(
                table.insert(id.clone(), item.clone()),
                model.insert(id, item)
            );
        }
        assert_eq!(*table, model);
        assert_exact(&table);
    }
    for id in model.keys() {
        table.remove(id);
    }
    assert!(table.by_thread.is_empty(), "empty buckets are dropped");
}

#[test]
fn an_ordinal_update_and_a_thread_move_drop_the_old_key() {
    let mut table = IndexedTranscriptTable::default();
    table.insert("x".into(), row("x", "a", 9));
    table.insert("y".into(), row("y", "a", 4));
    table.insert("x".into(), row("x", "a", 2));
    assert_eq!((table.max_ordinal("a"), table.thread_len("a")), (4, 2));
    table.insert("y".into(), row("y", "b", 4));
    assert_eq!((table.max_ordinal("a"), table.max_ordinal("b")), (2, 4));
    table.insert("x".into(), row("x", "b", 4));
    assert!(!table.by_thread.contains_key("a"));
    assert_eq!(table.max_ordinal("a"), 0);
    assert_exact(&table);
}

#[test]
fn rolled_back_savepoints_restore_the_index_and_the_next_ordinal() {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        for id in ["one", "two"] {
            let ordinal = next(tx, "a");
            tx.put(row(id, "a", ordinal));
        }
        let rows = &tx.state().tables.transcript;
        assert_eq!((rows["one"].ordinal, rows["two"].ordinal), (1, 2));

        let before = rows.by_thread.clone();
        let undone = tx
            .savepoint(|tx| {
                let ordinal = next(tx, "a");
                tx.put(row("three", "a", ordinal));
                tx.put(row("one", "a", 40));
                tx.put(row("one", "b", 41));
                tx.remove::<v1::TranscriptItem>("two");
                assert_exact(&tx.state().tables.transcript);
                assert_eq!(next(tx, "a"), 4);
                Err::<(), _>(DaemonError::Invalid("undo".into()))
            })
            .expect("the savepoint machinery holds");
        assert!(undone.is_err());
        assert_eq!(tx.state().tables.transcript.by_thread, before);
        assert_exact(&tx.state().tables.transcript);
        assert_eq!(next(tx, "a"), 3);
        Ok(())
    })
    .expect("run")
    .expect("decided");

    let before = state.tables.transcript.by_thread.clone();
    let rejected = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.put(row("four", "a", 90));
        Err::<(), _>(issue(v1::IssueCode::Unsupported))
    })
    .expect("run");
    assert!(rejected.is_err());
    assert_eq!(state.tables.transcript.by_thread, before);
}
