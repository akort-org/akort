//! Each row changed with plain SQL is told once per committed transaction, and only to those who may see it.

use super::super::codec::tests::logged;
use super::super::raw_rows::RAW_TABLES;
use super::*;
use crate::error::{Rejection, invalid};
use crate::state::{Entity, NodeMeta};
use crate::test_support::TempDir;

const NODE: &str = "n1";
const MISSION: &str = "m1";

/// An insert, an update and a delete of one row of each table, and the id its events carry.
const WRITES: [(&str, &str, [&str; 3]); 5] = [
    (
        "account_sources",
        "a1",
        [
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
               refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('a1', 'codex', 'a1', 'local', 0, 'local_harness', '/h/a1', 1, 1)",
            "UPDATE account_sources SET label = 'Work'",
            "DELETE FROM account_sources",
        ],
    ),
    (
        "browser_tab_policies",
        "b1",
        [
            "INSERT INTO browser_tab_policies VALUES ('b1', 'owner', 'm', 'p', '1', '0', 'd',
               'https://a.test', 'user_attached', 'not_required', 1, NULL)",
            "UPDATE browser_tab_policies SET revoked_at_ms = 2",
            "DELETE FROM browser_tab_policies",
        ],
    ),
    (
        "thread_read_grants",
        "g1",
        [
            "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
               target_thread_id, target_mission_id, created_at_ms)
             VALUES ('g1', 'owner', 'agent', 'a', 't', 'm', 1)",
            "UPDATE thread_read_grants SET revoked_at_ms = 2, revoked_by = 'owner'",
            "DELETE FROM thread_read_grants",
        ],
    ),
    (
        "model_approval_policies",
        "lead/opus",
        [
            "INSERT INTO model_approval_policies VALUES ('lead', 'opus', 1, NULL, 1, 1)",
            "UPDATE model_approval_policies SET policy_revision = 2",
            "DELETE FROM model_approval_policies",
        ],
    ),
    (
        "node_pipelining",
        NODE,
        [
            MARK,
            "UPDATE node_pipelining SET code_ready = 0",
            "DELETE FROM node_pipelining",
        ],
    ),
];

/// The statement of `put_mark`, whose conflict rule must not reach the triggers.
const MARK: &str = "INSERT INTO node_pipelining (node_id, code_ready, code_ready_sha)
     VALUES ('n1', 1, hex(zeroblob(20)))
     ON CONFLICT(node_id) DO UPDATE SET code_ready = excluded.code_ready";

fn open(dir: &TempDir) -> Store {
    Store::open(
        OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env-raw"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store")
}

/// Runs one internal transaction and gives back what it published.
async fn published(
    store: &Store,
    decide: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
) -> Vec<LoggedEvent> {
    let mut live = store.events.subscribe();
    let run = store.run(move |w| w.internal(decide)).await;
    let _accepted_or_refused = run.expect("run").expect("no storage error");
    std::iter::from_fn(|| live.try_recv().ok())
        .flat_map(|batch| batch.events.clone())
        .collect()
}

fn names(events: &[LoggedEvent]) -> Vec<String> {
    let name = |(_, event, _): &LoggedEvent| {
        let change = event.change.as_ref().expect("a change");
        let (kind, id) = change_identity(change);
        match change {
            Change::Invalidated(_) => format!("changed {kind} {id}"),
            Change::Deleted(_) => format!("deleted {kind} {id}"),
            _ => format!("row {kind}"),
        }
    };
    events.iter().map(name).collect()
}

fn write(tx: &Tx, sql: &str) {
    tx.sql().execute_batch(sql).expect(sql);
}

fn put_node(tx: &mut Tx) {
    let meta = NodeMeta {
        mission_id: MISSION.into(),
        ..Default::default()
    };
    tx.internal().nodes.insert(NODE.into(), meta);
    tx.put(v1::PlanNode {
        id: NODE.into(),
        ..Default::default()
    });
}

async fn with_node(store: &Store) {
    let told = published(store, |tx| {
        put_node(tx);
        Ok(())
    });
    assert_eq!(names(&told.await), ["row plan_nodes"]);
}

#[tokio::test]
async fn every_insert_update_and_delete_is_one_event_for_those_who_may_see_it() {
    let dir = TempDir::new("raw-each");
    let store = open(&dir);
    let allow_deletes = "DROP TRIGGER account_sources_never_deleted;
         DROP TRIGGER browser_tab_policies_never_deleted;
         DROP TRIGGER model_approval_policies_never_deleted;";
    let allowed = store.run(move |w| w.conn().execute_batch(allow_deletes));
    allowed.await.expect("run").expect("allow deletes");
    with_node(&store).await;
    assert_eq!(
        WRITES.map(|(table, ..)| table),
        RAW_TABLES.map(|raw| raw.table)
    );
    let mut variants = 0;
    for (table, id, writes) in WRITES {
        for sql in writes {
            let told = published(&store, move |tx| {
                write(tx, sql);
                Ok(())
            });
            let told = told.await;
            assert_eq!(names(&told), [format!("changed {table} {id}")], "{sql}");
            let scope = &told[0].2;
            let seen_by = (scope.audience, scope.mission_id.as_deref());
            let owner = Some(v1::ActivityAudience::Owner as i32);
            let expected = if table == "node_pipelining" {
                (None, Some(MISSION))
            } else {
                (owner, None)
            };
            assert_eq!(seen_by, expected, "{sql}");
            variants += 1;
        }
    }
    assert_eq!(variants, 15, "five tables, three writes each");
    println!("variants: {variants}");
}

#[tokio::test]
async fn many_writes_of_one_row_in_one_transaction_are_one_event() {
    let dir = TempDir::new("raw-once");
    let store = open(&dir);
    with_node(&store).await;
    let told = published(&store, |tx| {
        write(tx, WRITES[0].2[0]);
        for _ in 0..9 {
            write(tx, WRITES[0].2[1]);
        }
        for _ in 0..3 {
            write(tx, MARK);
        }
        tx.savepoint(|tx| {
            write(tx, MARK);
            Ok::<_, DaemonError>(())
        })
        .expect("savepoint usable")
        .expect("kept");
        Ok(())
    });
    let expected = ["changed account_sources a1", "changed node_pipelining n1"];
    assert_eq!(names(&told.await), expected);
}

#[tokio::test]
async fn what_changes_or_commits_nothing_tells_nothing() {
    let dir = TempDir::new("raw-none");
    let store = open(&dir);
    let [insert, update, _] = WRITES[0].2;
    let no_row = published(&store, move |tx| {
        write(tx, update);
        Ok(())
    });
    assert_eq!(names(&no_row.await), [""; 0], "no row was hit");

    let undone = published(&store, move |tx| {
        let refused = tx.savepoint(|tx| {
            write(tx, insert);
            Err::<(), _>(DaemonError::Invalid("refused".into()))
        });
        assert!(refused.expect("savepoint usable").is_err());
        write(tx, WRITES[2].2[0]);
        Ok(())
    });
    let expected = ["changed thread_read_grants g1"];
    assert_eq!(names(&undone.await), expected, "the savepoint rolled back");

    let refused = published(&store, move |tx| {
        write(tx, insert);
        Err(invalid())
    });
    assert_eq!(names(&refused.await), [""; 0], "the transaction is refused");
    let next = published(&store, |_| Ok(())).await;
    assert_eq!(names(&next), [""; 0], "no note outlives its transaction");
}

#[tokio::test]
async fn a_command_tells_the_change_before_its_receipt_and_a_refused_one_only_the_receipt() {
    let dir = TempDir::new("raw-command");
    let store = open(&dir);
    for (accept, expected) in [
        (false, &["row receipts"][..]),
        (true, &["changed account_sources a1", "row receipts"][..]),
    ] {
        let envelope = CommandEnvelope {
            method: "AddAccount",
            actor: "owner".into(),
            sender: crate::identity::ActorKind::Owner,
            device: "desktop-local".into(),
            request_id: akort_proto::new_request_id(),
            target: None,
            request: Vec::new(),
            redacted_request: None,
        };
        let mut live = store.events.subscribe();
        let receipt = store.run(move |w| {
            w.command(&envelope, |tx| {
                write(tx, WRITES[0].2[0]);
                if accept {
                    Ok(Accepted::completed(1, None))
                } else {
                    Err(invalid())
                }
            })
        });
        let receipt = receipt.await.expect("run").expect("receipt");
        let batch = live.try_recv().expect("a batch");
        assert_eq!(names(&batch.events), expected);
        let committed = receipt.committed_at.expect("a cursor").cursor;
        assert_eq!((committed, batch.head), (store.head(), store.head()));
    }
}

#[tokio::test]
async fn the_deletion_of_a_node_speaks_for_its_row() {
    let dir = TempDir::new("raw-deleted");
    let store = open(&dir);
    with_node(&store).await;
    let marked = published(&store, |tx| {
        write(tx, MARK);
        Ok(())
    });
    assert_eq!(names(&marked.await), ["changed node_pipelining n1"]);
    let mut live = store.events.subscribe();
    let log = store.run(|w| {
        logged(|| {
            let decided = w.internal(|tx| {
                tx.savepoint(|tx| {
                    tx.remove::<v1::PlanNode>(NODE);
                    tx.internal().nodes.remove(NODE);
                    Ok::<_, DaemonError>(())
                })
                .expect("savepoint usable")
                .expect("kept");
                write(tx, "DELETE FROM node_pipelining");
                Ok(())
            });
            decided.expect("no storage error").expect("accepted");
        })
    });
    let log = log.await.expect("run");
    assert!(!log.contains("raw_row_without_node"), "{log}");
    let removed = live.try_recv().expect("a batch");
    let deleted = format!("deleted {} {NODE}", v1::PlanNode::KIND);
    assert_eq!(names(&removed.events), [deleted]);
    assert_eq!(removed.events[0].2.mission_id.as_deref(), Some(MISSION));
}

#[tokio::test]
async fn a_row_without_a_node_tells_nothing_and_logs_one_error() {
    let dir = TempDir::new("raw-orphan");
    let store = open(&dir);
    let mut live = store.events.subscribe();
    let log = store.run(|w| {
        logged(|| {
            let decided = w.internal(|tx| {
                write(tx, MARK);
                Ok(())
            });
            decided.expect("no storage error").expect("accepted");
        })
    });
    let log = log.await.expect("run");
    assert!(live.try_recv().is_err(), "nothing is published");
    assert_eq!(log.lines().count(), 1, "{log}");
    for part in [
        "ERROR",
        "raw_row_without_node",
        "table=node_pipelining",
        "key=n1",
    ] {
        assert!(log.contains(part), "{part}: {log}");
    }
}

#[tokio::test]
async fn the_triggers_are_not_part_of_the_database_file() {
    let dir = TempDir::new("raw-file");
    drop(open(&dir));
    let store = open(&dir);
    let count = |master: &str| {
        format!("SELECT COUNT(*) FROM {master} WHERE name GLOB 'note_*' OR name = 'raw_row_notes'")
    };
    let (in_file, on_writer) = (count("main.sqlite_master"), count("sqlite_temp_master"));
    let counted = store.run(move |w| {
        let read = |sql: &str| w.conn().query_row(sql, [], |row| row.get::<_, i64>(0));
        (read(&in_file), read(&on_writer))
    });
    let (in_file, on_writer) = counted.await.expect("run");
    assert_eq!(in_file.expect("count"), 0);
    assert_eq!(on_writer.expect("count"), 16, "a table and 15 triggers");
}
