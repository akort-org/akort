//! Artifact links decided from the reference index, against the same decision over every row.

use std::collections::BTreeMap;

use super::*;
use crate::error::DaemonError;
use crate::storage::{Tx, run_detached};
use crate::transcript::test_support::Rng;

type Model = BTreeMap<String, v1::TranscriptItem>;

fn pick<'v>(rng: &mut Rng, values: &[&'v str]) -> &'v str {
    values[rng.below(values.len() as u64) as usize]
}

fn random_ref(rng: &mut Rng) -> Option<v1::Ref> {
    if rng.below(8) == 0 {
        return None;
    }
    let kinds = ["artifacts", "artifact", "log", STAGED_BATCH_KIND, ""];
    Some(v1::Ref {
        environment_id: pick(rng, &["", "env", "env", "other"]).into(),
        ..reference(pick(rng, &kinds), pick(rng, &["art", "art", "art-2", ""]))
    })
}

/// Any reference shape a stored row can have, legacy attachments without an artifact included.
fn random_item(rng: &mut Rng) -> v1::TranscriptItem {
    let threads = ["thread-m1", "thread-m1", "thread-m2", "thread-gone", ""];
    let body = match rng.below(6) {
        0 => None,
        1 => Some(Body::Marker(v1::MarkerNotice::default())),
        2 => Some(Body::Tool(v1::ToolSummary {
            detail_ref: random_ref(rng),
            ..Default::default()
        })),
        3 => Some(Body::Handoff(v1::HandoffNotice {
            artifact_ref: random_ref(rng),
            ..Default::default()
        })),
        _ => Some(Body::Text(v1::TextSegment {
            continuation_ref: random_ref(rng),
            ..Default::default()
        })),
    };
    let attachments = (0..rng.below(3)).map(|_| v1::Attachment {
        id: pick(rng, &["art", "art-2", "upload", ""]).into(),
        artifact: random_ref(rng),
        ..Default::default()
    });
    let attachments = attachments.collect();
    v1::TranscriptItem {
        attachments,
        ..item(&format!("r-{}", rng.below(6)), pick(rng, &threads), body)
    }
}

/// How often the decision was `(linked, unlinked)`.
type Outcomes = (u32, u32);

fn assert_as_recounted(tx: &Tx, model: &Model, outcomes: &mut Outcomes) {
    let every: Vec<_> = model.values().cloned().collect();
    for artifact_id in ["art", "art-2", "upload"] {
        for mission in ["m1", "m2"] {
            let reader = Some(tx.transcripts());
            let linked = artifact_linked_to_mission(tx.state(), reader, mission, artifact_id);
            let recounted = linked_through(tx.state(), &every, mission, artifact_id);
            assert_eq!(linked, recounted, "{artifact_id} for {mission}: {every:?}");
            if linked {
                outcomes.0 += 1;
            } else {
                outcomes.1 += 1;
            }
        }
    }
}

fn churn(tx: &mut Tx, model: &mut Model, rng: &mut Rng, outcomes: &mut Outcomes, depth: u32) {
    for _ in 0..10 {
        match rng.below(6) {
            0 | 1 => {
                let id = format!("r-{}", rng.below(6));
                assert_eq!(tx.remove::<v1::TranscriptItem>(&id), model.remove(&id));
            }
            2 if depth < 2 => {
                let before = model.clone();
                let undo = rng.below(2) == 0;
                let outcome = tx.savepoint(|tx| {
                    churn(tx, model, rng, outcomes, depth + 1);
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
                let item = random_item(rng);
                model.insert(ref_id(&item.r#ref), item.clone());
                seed(tx.sql, item);
            }
        }
        assert_as_recounted(tx, model, outcomes);
    }
}

#[test]
fn random_links_decide_like_a_scan_of_every_row() {
    let own_refs = [
        None,
        Some(("artifacts", "")),
        Some(("artifacts", "env")),
        Some(("log", "env")),
        Some(("", "other")),
        Some((STAGED_BATCH_KIND, "env")),
    ];
    for (n, own) in own_refs.into_iter().enumerate() {
        let mut outcomes = Outcomes::default();
        for seed in 1..=3 {
            let mut state = state(&ledger(), []);
            if let Some((kind, environment)) = own {
                let mut artifact = artifact("owner");
                artifact.r#ref = Some(v1::Ref {
                    environment_id: environment.into(),
                    ..reference(kind, "art")
                });
                state.tables.artifacts.insert("art".into(), artifact);
            }
            let mut rng = Rng(seed * 0x9e37_79b9 + n as u64);
            run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
                let mut model = Model::new();
                for _ in 0..4 {
                    churn(tx, &mut model, &mut rng, &mut outcomes, 0);
                }
                Ok(())
            })
            .expect("run")
            .expect("accepted");
        }
        assert!(outcomes.0 > 20 && outcomes.1 > 20, "{own:?}: {outcomes:?}");
    }
}

#[test]
fn a_damaged_reference_index_denies() {
    let linked = |damage: &str| {
        let sql = ledger();
        let mut state = state(&sql, [link("1", "thread-m1"), link("2", "thread-gone")]);
        let artifact = artifact("owner");
        state.tables.artifacts.insert("art".into(), artifact);
        sql.execute_batch(damage).expect("damage");
        artifact_linked_to_mission(&state, Some(Transcripts::new(&sql)), "m1", "art")
    };
    assert!(linked(""));
    for damage in [
        "DELETE FROM transcript_items WHERE id = '1'",
        "DELETE FROM transcript_items WHERE id = '2'",
        "DELETE FROM transcript_refs WHERE item_id = '1'",
        "DELETE FROM transcript_refs",
        "DROP TABLE transcript_refs",
        "UPDATE transcript_items SET body = x'ff' WHERE id = '2'",
    ] {
        assert!(!linked(damage), "{damage}");
    }
}
