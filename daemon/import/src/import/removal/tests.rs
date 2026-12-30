//! Whether an import may be removed, against a count over every stored row.

mod compressed;
mod umcode;

use std::collections::{BTreeMap, HashSet};

use super::verify::{StoredRows, extra_transcripts};
use super::*;
use crate::error::{DaemonError, Rejection, gate_blocked};
use crate::import::source::SourceKind;
use crate::import::store::{ImportRecord, ImportRow};
use crate::state::{DaemonState, ref_id};
use crate::storage::run_detached;
use crate::transcript::test_support::{Rng, row};
use akort_proto::v1::IssueCode;

type Model = BTreeMap<String, v1::TranscriptItem>;

const THREADS: [&str; 4] = ["import-i", "import-i2", "thread-root", ""];

fn session(created: &[&str]) -> ImportRow {
    let created = created.iter().map(|id| v1::Ref {
        kind: TRANSCRIPT.into(),
        id: (*id).into(),
        revision: 1,
        ..Default::default()
    });
    ImportRow {
        id: "i".into(),
        actor: "owner".into(),
        kind: SourceKind::Session,
        path: String::new(),
        state: State::Committed,
        record: ImportRecord {
            created: created.collect(),
            ..Default::default()
        },
    }
}

/// The blocker and count the scan over all rows named, or `None` when removal may go ahead.
fn recounted(model: &Model, row: &ImportRow, copy: &v1::Ref) -> Option<(v1::Ref, u64)> {
    for created in &row.record.created {
        let current = model.get(&created.id).and_then(|item| item.r#ref.as_ref());
        if current.map(|r| r.revision) != Some(created.revision) {
            return Some((created.clone(), 1));
        }
    }
    let created: HashSet<&str> = row.record.created.iter().map(|r| r.id.as_str()).collect();
    let extra = model
        .iter()
        .filter(|(id, item)| item.thread_id == "import-i" && !created.contains(id.as_str()))
        .count() as u64;
    (extra > 0).then(|| (copy.clone(), extra))
}

fn assert_as_recounted(tx: &Tx, model: &Model) -> bool {
    let copy = tx.make_ref(super::THREADS, "import-i", 0);
    let mut removable = false;
    for created in [&["r-0", "r-1"][..], &["r-0"], &[]] {
        let row = session(created);
        let decided = verify_removable(tx, &row, &copy);
        let expected = recounted(model, &row, &copy);
        removable |= expected.is_none() && !created.is_empty();
        let expected = expected.map(|(blocker, count)| gate_blocked(blocker, count).into_issue());
        assert_eq!(
            decided.err().map(Rejection::into_issue),
            expected,
            "{model:?}"
        );
    }
    for thread in THREADS {
        let mut created = StoredRows::from([("r-0", None), ("r-1", None)]);
        let scanned = model
            .iter()
            .filter(|(id, item)| item.thread_id == thread && !created.contains_key(id.as_str()))
            .count() as u64;
        let extra = extra_transcripts(tx, &[thread.to_owned()], &mut created).expect("rows");
        assert_eq!(extra, scanned, "{thread:?}");
        for (id, revision) in created {
            let stored = model.get(id).and_then(|item| item.r#ref.as_ref());
            assert_eq!(revision, stored.map(|r| r.revision), "{id}");
        }
    }
    removable
}

fn churn(tx: &mut Tx, model: &mut Model, rng: &mut Rng, depth: u32) -> bool {
    let mut removable = false;
    for _ in 0..10 {
        match rng.below(6) {
            0..=2 => {
                let id = format!("r-{}", rng.below(4));
                assert_eq!(tx.remove::<v1::TranscriptItem>(&id), model.remove(&id));
            }
            3 if depth < 2 => {
                let before = model.clone();
                let undo = rng.below(2) == 0;
                let outcome = tx.savepoint(|tx| {
                    removable |= churn(tx, model, rng, depth + 1);
                    if undo {
                        return Err(DaemonError::Invalid("undo".into()));
                    }
                    Ok(())
                });
                assert_eq!(outcome.expect("usable").is_err(), undo);
                if undo {
                    *model = before;
                }
            }
            _ => {
                let thread = THREADS[(rng.below(8) as usize).saturating_sub(4)];
                let mut item = row(&format!("r-{}", rng.below(4)), thread, rng.below(3));
                item.r#ref.as_mut().expect("ref").revision = 1 + rng.below(5) / 4;
                model.insert(ref_id(&item.r#ref), item.clone());
                tx.put(item);
            }
        }
        removable |= assert_as_recounted(tx, model);
    }
    removable
}

#[test]
fn random_edits_block_a_removal_exactly_when_a_scan_would() {
    let mut removable = false;
    for seed in 1..=25 {
        let (mut model, mut rng) = (Model::new(), Rng(seed * 0x9e37_79b9));
        run_detached(
            &mut DaemonState::default(),
            "env",
            chrono::Utc::now(),
            |tx| {
                for _ in 0..4 {
                    removable |= churn(tx, &mut model, &mut rng, 0);
                }
                Ok(())
            },
        )
        .expect("run")
        .expect("accepted");
    }
    assert!(removable, "some state must allow the removal");
}

#[test]
fn an_unreadable_transcript_blocks_the_removal() {
    run_detached(
        &mut DaemonState::default(),
        "env",
        chrono::Utc::now(),
        |tx| {
            tx.put(row("r-0", "import-i", 1));
            let copy = tx.make_ref(super::THREADS, "import-i", 0);
            verify_removable(tx, &session(&["r-0"]), &copy)?;
            tx.sql
                .execute_batch("ALTER TABLE transcript_items RENAME TO gone")
                .expect("damage");
            for created in [&["r-0"][..], &[]] {
                let refused = verify_removable(tx, &session(created), &copy);
                let code = refused.expect_err("unreadable").code();
                assert_eq!(code, Some(IssueCode::Unsupported));
            }
            Ok(())
        },
    )
    .expect("run")
    .expect("accepted");
}
