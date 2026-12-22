use std::collections::BTreeMap;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;

use crate::error::{DaemonError, Rejection, issue};
use crate::harness::pool::SessionKey;
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{AgentMeta, DaemonState, ref_id};
use crate::storage::{Tx, run_detached};
use crate::transcript::test_support::{Rng, recounted, row};

type Model = BTreeMap<String, v1::TranscriptItem>;

fn detached(
    state: &mut DaemonState,
    decide: impl FnOnce(&mut Tx) -> Result<(), Rejection>,
) -> Result<Result<(), Rejection>, DaemonError> {
    run_detached(state, "env", chrono::Utc::now(), decide)
}

/// A row whose thread, ordinal, body kind and references all vary, so a rewrite changes each column.
fn random_row(rng: &mut Rng) -> v1::TranscriptItem {
    let id = format!("r-{}", rng.below(25));
    let thread = ["", "a", "b", "import-i"][rng.below(4) as usize];
    let mut item = row(&id, thread, rng.below(12));
    item.turn_id = format!("turn-{}", rng.below(3));
    let target = |rng: &mut Rng| {
        let kind = ["artifact", STAGED_BATCH_KIND][rng.below(2) as usize];
        v1::Ref {
            kind: kind.into(),
            id: format!("x-{}", rng.below(4)),
            ..Default::default()
        }
    };
    item.body = match rng.below(4) {
        0 => None,
        1 => Some(Body::Marker(v1::MarkerNotice {
            marker_id: format!("m-{}", rng.below(5)),
            ..Default::default()
        })),
        2 => Some(Body::Tool(v1::ToolSummary {
            detail_ref: Some(target(rng)),
            ..Default::default()
        })),
        _ => Some(Body::Text(v1::TextSegment {
            continuation_ref: Some(target(rng)),
            ..Default::default()
        })),
    };
    item.attachments = (0..rng.below(3))
        .map(|n| v1::Attachment {
            id: format!("x-{n}"),
            media_type: "image/png".into(),
            byte_size: 1,
            sha256: "0".repeat(64),
            name: "shot.png".into(),
            artifact: Some(target(rng)),
            ..Default::default()
        })
        .collect();
    item
}

fn assert_holds(tx: &Tx, model: &Model) {
    let (rows, _) = recounted(tx.sql);
    let ids: Vec<&String> = rows.iter().map(|row| &row.0).collect();
    assert_eq!(ids, model.keys().collect::<Vec<_>>());
    for (id, item) in model {
        assert_eq!(tx.transcripts().get(id).expect("row").as_ref(), Some(item));
    }
}

/// Random puts, removes and nested savepoints, a third of which roll back.
fn churn(tx: &mut Tx, model: &mut Model, rng: &mut Rng, depth: u32) {
    for _ in 0..12 {
        match rng.below(6) {
            0 | 1 => {
                let id = format!("r-{}", rng.below(25));
                assert_eq!(tx.remove::<v1::TranscriptItem>(&id), model.remove(&id));
            }
            2 if depth < 3 => {
                let before = model.clone();
                let stored = recounted(tx.sql);
                let fails = rng.below(3) == 0;
                let outcome = tx.savepoint(|tx| {
                    churn(tx, model, rng, depth + 1);
                    if fails {
                        return Err(DaemonError::Invalid("undo".into()));
                    }
                    Ok(())
                });
                assert_eq!(outcome.expect("usable").is_err(), fails);
                if fails {
                    *model = before;
                    assert_eq!(recounted(tx.sql), stored, "cursors included");
                }
            }
            _ => {
                let item = random_row(rng);
                model.insert(ref_id(&item.r#ref), item.clone());
                tx.put(item);
            }
        }
    }
    assert_holds(tx, model);
}

#[test]
fn random_edits_and_nested_rollbacks_match_a_full_recount() {
    for seed in 1..=40 {
        let (mut model, mut rng) = (Model::new(), Rng(seed * 0x9e37_79b9));
        detached(&mut DaemonState::default(), |tx| {
            for _ in 0..6 {
                churn(tx, &mut model, &mut rng, 0);
            }
            for id in model.keys() {
                assert!(tx.remove::<v1::TranscriptItem>(id).is_some());
            }
            assert_eq!(recounted(tx.sql), Default::default());
            Ok(())
        })
        .expect("run")
        .expect("accepted");
    }
}

fn put_next(tx: &mut Tx, id: &str) -> u64 {
    let ordinal = tx.transcripts().max_ordinal("t").expect("newest") + 1;
    tx.put(row(id, "t", ordinal));
    ordinal
}

#[test]
fn rows_put_in_one_transaction_take_different_ordinals() {
    detached(&mut DaemonState::default(), |tx| {
        assert_eq!((put_next(tx, "one"), put_next(tx, "two")), (1, 2));
        let undone = tx.savepoint(|tx| {
            assert_eq!((put_next(tx, "three"), put_next(tx, "four")), (3, 4));
            tx.remove::<v1::TranscriptItem>("two");
            Err::<(), _>(DaemonError::Invalid("undo".into()))
        });
        assert!(undone.expect("usable").is_err());
        assert_eq!((put_next(tx, "five"), put_next(tx, "six")), (3, 4));
        let kept = tx.savepoint(|tx| Ok::<_, DaemonError>(put_next(tx, "seven")));
        assert_eq!(kept.expect("usable").expect("kept"), 5);
        let ids = tx.transcripts().thread_item_ids("t").expect("ids");
        assert_eq!(ids, ["one", "two", "five", "six", "seven"]);
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}

#[test]
fn a_cold_recovery_report_gives_its_two_rows_different_ordinals() {
    let mut state = DaemonState::default();
    let agent = v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: "a1".into(),
            ..Default::default()
        }),
        thread_id: "t".into(),
        ..Default::default()
    };
    state.tables.agents.insert("a1".into(), agent);
    let meta = AgentMeta::default();
    state.internal.agents.insert("a1".into(), meta);
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: "claude".into(),
        provider_key: "claude".into(),
        account_key: "acct".into(),
    };
    detached(&mut state, |tx| {
        put_next(tx, "earlier");
        crate::mission::report_cold_recovery(tx, &key)?;
        let rows = tx.transcripts().thread_range("t", 0..=u64::MAX);
        let rows = rows.expect("rows");
        let ordinals: Vec<u64> = rows.iter().map(|row| row.ordinal).collect();
        assert_eq!(ordinals, [1, 2, 3], "{rows:?}");
        assert!(matches!(rows[1].body, Some(Body::Text(_))));
        assert!(matches!(rows[2].body, Some(Body::Marker(_))));
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}

#[test]
fn an_ordinal_past_the_column_range_aborts_the_transaction() {
    let refused = detached(&mut DaemonState::default(), |tx| {
        tx.put(row("top", "t", i64::MAX as u64));
        assert_eq!(
            tx.transcripts().max_ordinal("t").expect("newest"),
            i64::MAX as u64
        );
        tx.put(row("past", "t", i64::MAX as u64 + 1));
        Ok(())
    });
    let error = refused.expect_err("inadmissible").to_string();
    assert!(
        error.contains("past") && error.contains("exceeds"),
        "{error}"
    );
}

#[test]
fn a_detached_run_reports_an_ignored_write_failure() {
    for (action, cause) in [("ABORT", "refused"), ("ROLLBACK", "refused")] {
        let mut state = DaemonState::default();
        let refused = detached(&mut state, |tx| {
            tx.sql
                .execute_batch(&format!(
                    "CREATE TEMP TRIGGER bad BEFORE INSERT ON transcript_items WHEN NEW.id = 'bad'
                     BEGIN SELECT RAISE({action}, '{cause}'); END"
                ))
                .map_err(|_| issue(v1::IssueCode::Unsupported))?;
            tx.put(row("bad", "t", 1));
            tx.put(v1::Agent::default());
            Ok(())
        });
        let error = refused.expect_err(action).to_string();
        assert!(error.contains(cause), "{action}: {error}");
        assert!(state.tables.agents.is_empty(), "{action}");
    }
}
