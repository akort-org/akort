//! One refused removal per blocker, and none for what the import itself wrote.

use super::cases::{Case, KIND_CASES, STATE_CASES};
use super::*;
use crate::import::store;

/// The entity a refusal points at, and its count.
fn blocker(refused: Option<v1::Issue>) -> Option<(String, u64)> {
    let issue = refused?;
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    Some((
        issue.blockers.expect("blocker").id,
        issue.blocker_count.expect("count"),
    ))
}

fn blocked_by_mission(count: u64) -> Option<(String, u64)> {
    Some((MISSION.to_owned(), count))
}

#[test]
fn every_foreign_kind_and_state_entry_blocks() {
    imported(|tx, _| {
        assert_eq!(refusal_after(tx, |_| ()), None);
        for (name, change) in KIND_CASES.iter().chain(STATE_CASES) {
            let refused = blocker(refusal_after(tx, change));
            assert_eq!(refused, blocked_by_mission(1), "{name}");
        }
    });
}

#[test]
fn every_foreign_sql_row_blocks() {
    imported(|tx, _| {
        relax_schema(tx);
        for (table, class) in SQL_TABLES {
            let Class::Blocks(rows) = class else { continue };
            for column in rows.columns {
                let refused = refusal_after(tx, |tx| insert(tx, table, column, NODE));
                assert_eq!(blocker(refused), blocked_by_mission(1), "{table}.{column}");
            }
        }
    });
}

#[test]
fn a_missing_changed_or_unknown_created_entity_blocks() {
    imported(|tx, _| {
        let copy = named(MISSIONS, MISSION);
        let row = || store::find_by_copy(tx.sql(), &copy, tx.actor).expect("import");
        verify_removable(tx, &row(), &copy).expect("untouched");
        let damages: [fn(&mut v1::Ref); 3] = [
            |entity| entity.id.push_str("-gone"),
            |entity| entity.revision += 1,
            |entity| entity.kind = "waves".into(),
        ];
        for index in 0..row().record.created.len() {
            for damage in damages {
                let mut row = row();
                let entity = &mut row.record.created[index];
                damage(entity);
                let entity = entity.clone();
                let refused = verify_removable(tx, &row, &copy).expect_err("damaged");
                let expected = gate_blocked(entity.clone(), 1).into_issue();
                assert_eq!(refused.into_issue(), expected, "{entity:?}");
            }
        }
    });
}

#[test]
fn a_transcript_row_the_import_did_not_write_blocks() {
    imported(|tx, created| {
        for agent in created.iter().filter(|entity| entity.kind == AGENTS) {
            let thread = format!("thread-{}", agent.id);
            let refused = refusal_after(tx, |tx| {
                tx.put(crate::transcript::test_support::row("late", &thread, 9));
            });
            assert_eq!(blocker(refused), blocked_by_mission(1), "{thread}");
        }
        let elsewhere = refusal_after(tx, |tx| {
            tx.put(crate::transcript::test_support::row("late", "thread-x", 9));
        });
        assert_eq!(elsewhere, None);
    });
}

fn agent<'t>(tx: &'t mut Tx<'_>) -> &'t mut AgentMeta {
    tx.internal().agents.get_mut(AGENT).expect("agent")
}

fn mission<'t>(tx: &'t mut Tx<'_>) -> &'t mut MissionMeta {
    tx.internal().missions.get_mut(MISSION).expect("mission")
}

fn node(tx: &mut Tx, change: impl FnOnce(&mut NodeMeta)) {
    let mut meta = tx.internal().nodes.get(NODE).expect("node").clone();
    change(&mut meta);
    tx.internal().nodes.insert(NODE.into(), meta);
}

const METADATA: &[Case] = &[
    ("mission permissions", |tx| {
        mission(tx).runtime_mode = Some(v1::RuntimeMode::FullAccess as i32);
    }),
    ("mission interaction mode", |tx| {
        mission(tx).interaction_mode = Some(1);
    }),
    ("mission moved to another environment", |tx| {
        mission(tx).owner_environment_id = "elsewhere".into();
    }),
    ("mission plan", |tx| mission(tx).plan_revision += 1),
    ("mission metadata gone", |tx| {
        tx.internal().missions.remove(MISSION);
    }),
    ("agent permissions", |tx| {
        agent(tx).runtime_mode = Some(ScopedMode::default());
    }),
    ("agent wake", |tx| {
        agent(tx).system_inbox.push(SystemWake::default());
    }),
    ("agent turn", |tx| agent(tx).turn_id.push('0')),
    ("agent running", |tx| agent(tx).turn_settled = false),
    ("agent stopped", |tx| agent(tx).explicit_stop = true),
    ("agent of another mission", |tx| {
        agent(tx).mission_id = "mission-x".into();
    }),
    ("agent metadata gone", |tx| {
        tx.internal().agents.remove(AGENT);
    }),
    ("agent origin gone", |tx| {
        delete_migrated_thread_meta(tx.sql(), AGENT).expect("delete");
    }),
    ("node verification", |tx| {
        node(tx, |meta| meta.attestation = Some(Attestation::default()));
    }),
    ("node running", |tx| node(tx, |meta| meta.running = true)),
    ("node repository", |tx| {
        node(tx, |meta| meta.repo_id = "atlas/app".into());
    }),
    ("node of another mission", |tx| {
        node(tx, |meta| meta.mission_id = "mission-x".into());
    }),
    ("node metadata gone", |tx| {
        tx.internal().nodes.remove(NODE);
    }),
];

#[test]
fn metadata_changed_without_a_new_revision_blocks() {
    imported(|tx, _| {
        for (name, change) in METADATA {
            let (id, count) = blocker(refusal_after(tx, change)).expect(name);
            assert!(
                [MISSION, AGENT, NODE].contains(&id.as_str()),
                "{name}: {id}"
            );
            assert_eq!(count, 1, "{name}");
        }
        let both = refusal_after(tx, |tx| {
            agent(tx).explicit_stop = true;
            node(tx, |meta| meta.running = true);
        });
        assert_eq!(blocker(both), blocked_by_mission(2));
    });
}

#[test]
fn the_environment_recorded_at_commit_is_compared() {
    imported(|tx, _| {
        tx.env = "renamed";
        assert_eq!(refusal_after(tx, |_| ()), None);
    });
}

/// Stores one session import as its commit leaves it.
fn put_session(tx: &Tx, kind: SourceKind, mission: &str, created: Vec<v1::Ref>, last: State) {
    let mut row = ImportRow {
        id: "scoped".into(),
        actor: "someone else".into(),
        kind,
        path: "/s.jsonl".into(),
        state: State::Previewed,
        record: ImportRecord {
            created,
            mission_id: Some(mission.into()),
            snapshot_flavor: kind.stored_flavor().map(str::to_owned),
            ..Default::default()
        },
    };
    store::insert(tx.sql(), &row, 1).expect("insert");
    for state in [State::Staged, State::Committed, State::Removed] {
        if row.state == last {
            break;
        }
        let from = std::mem::replace(&mut row.state, state);
        store::update(tx.sql(), &row, from, 1).expect("advance");
    }
}

#[test]
fn a_session_import_scoped_to_the_mission_blocks_while_committed() {
    use SourceKind::{Session, T3Code};
    imported(|tx, _| {
        let item = || vec![named(TRANSCRIPT, "transcript-s")];
        for (kind, mission, created, state, expected) in [
            (Session, MISSION, item(), State::Committed, true),
            (Session, "mission-x", item(), State::Committed, false),
            (Session, MISSION, Vec::new(), State::Committed, false),
            (Session, MISSION, item(), State::Staged, false),
            (Session, MISSION, item(), State::Removed, false),
            (T3Code, MISSION, item(), State::Committed, false),
        ] {
            let refused = refusal_after(tx, |tx| put_session(tx, kind, mission, created, state));
            let expected = expected.then(|| blocked_by_mission(1)).flatten();
            assert_eq!(blocker(refused), expected, "{kind:?} {mission} {state:?}");
        }
    });
}

#[test]
fn unreadable_import_records_refuse() {
    imported(|tx, _| {
        let refused = refusal_after(tx, |tx| {
            put_session(tx, SourceKind::Session, "m", Vec::new(), State::Previewed);
            tx.sql()
                .execute_batch(
                    "DROP TRIGGER IF EXISTS import_sessions_transition;
                     UPDATE import_sessions SET state = 'committed', preview = x'ff' WHERE import_id = 'scoped'",
                )
                .expect("damage");
        });
        let code = refused.expect("refused").code;
        assert_eq!(code, Some(IssueCode::Unsupported as i32));
    });
}
