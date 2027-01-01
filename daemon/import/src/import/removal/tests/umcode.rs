//! Removal of a tree that the real commit path wrote.
#![allow(
    clippy::duplicate_mod,
    reason = "the commit harness, the blocker cases and the classes are private to their own tests"
)]

mod blockers;
#[path = "../footprint/tests/cases.rs"]
mod cases;
mod complete;
#[path = "../../commit/tests/support.rs"]
#[allow(dead_code)]
mod support;
#[path = "../footprint/tables.rs"]
#[allow(dead_code)]
mod tables;

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;

use super::*;
use crate::import::commit::commit_snapshot;
use crate::import::snapshots::{LoadedThreadTurns, MigrationPlan, MigrationThread, MigrationTurn};
use crate::import::source::{Scan, ScannedItem};
use crate::import::umcode::{AgentSlot, LoadedTree, TreeOutline};
use crate::state::*;
use support::*;
use tables::{Class, SQL_TABLES};

const PROJECT: &str = "project-000001";
const MISSION: &str = "mission-000002";
const AGENT: &str = "agent-000003";
const THREAD: &str = "thread-agent-000003";
const ITEM: &str = "transcript-000007";
const NODE: &str = "node-000019";
const EDGE: &str = "edge-000023";
const PR: &str = "pr-acme/app-12";

fn named(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision: 1,
        ..Default::default()
    }
}

fn row(id: &str) -> Option<v1::Ref> {
    Some(named("", id))
}

/// Runs `check` on one committed tree; the constants above name rows of it.
fn imported(check: impl FnOnce(&mut Tx, &[v1::Ref])) {
    with_tx(|tx| {
        let threads = vec![("t", Some(loaded(&["hi"], 120, Some(full_tree()))))];
        let created = stored(tx, |tx| commit(tx, SourceKind::T3Code, threads))
            .expect("commit")
            .created;
        for (kind, id) in [
            (PROJECTS, PROJECT),
            (MISSIONS, MISSION),
            (AGENTS, AGENT),
            (TRANSCRIPT, ITEM),
            ("plan_nodes", NODE),
            ("edges", EDGE),
            ("prs", PR),
        ] {
            assert!(created.iter().any(|r| r.kind == kind && r.id == id), "{id}");
        }
        check(tx, &created);
    });
}

fn remove(tx: &mut Tx, copy: v1::Ref) -> Decision {
    let request = v1::RemoveImportRequest {
        meta: Some(v1::CommandMeta::default()),
        copy_ref: Some(copy),
    };
    stored(tx, |tx| remove_import(tx, &request))
}

/// Runs `body` in a savepoint of its own, which writes the internal entries it changed before the commit does.
fn stored<R>(tx: &mut Tx, body: impl FnOnce(&mut Tx) -> R) -> R {
    let done = tx.savepoint(|tx| Ok::<_, DaemonError>(body(tx)));
    done.expect("usable").expect("stored")
}

/// Runs `body` and undoes everything it did.
fn undone<R>(tx: &mut Tx, body: impl FnOnce(&mut Tx) -> R) -> R {
    let mut result = None;
    let undone = tx.savepoint(|tx| {
        result = Some(body(tx));
        Err::<(), _>(DaemonError::Invalid("undo".into()))
    });
    assert!(undone.expect("usable").is_err());
    result.expect("ran")
}

/// What removing the tree says after `change`; a refusal must leave the state as `change` left it.
fn refusal_after(tx: &mut Tx, change: impl FnOnce(&mut Tx)) -> Option<v1::Issue> {
    undone(tx, |tx| {
        change(tx);
        let before = format!("{:?}", tx.state());
        let refused = remove(tx, named(MISSIONS, MISSION)).err()?;
        assert_eq!(
            format!("{:?}", tx.state()),
            before,
            "a refusal changed state"
        );
        Some(refused.into_issue())
    })
}

/// Inserts a row whose `column` is `value`; other required columns get a filler that keeps it in force.
fn insert(tx: &Tx, table: &str, column: &str, value: &str) {
    let mut info = tx
        .sql()
        .prepare("SELECT name, type FROM pragma_table_info(?1) WHERE \"notnull\" OR name = ?2")
        .expect("info");
    let columns = info
        .query_map([table, column], |row| {
            let (name, kind): (String, String) = (row.get(0)?, row.get(1)?);
            let literal = match (name.as_str(), kind.as_str()) {
                (name, _) if name == column => format!("'{value}'"),
                ("unresolved", _) => "1".into(),
                (_, "INTEGER") => "0".into(),
                _ => "'x'".into(),
            };
            Ok((name, literal))
        })
        .expect("columns");
    let (names, values): (Vec<_>, Vec<_>) = columns.map(|column| column.expect("column")).unzip();
    let (names, values) = (names.join(", "), values.join(", "));
    let insert = format!("INSERT INTO {table} ({names}) VALUES ({values})");
    tx.sql().execute(&insert, []).expect(&insert);
}

/// Lets a filler row stand for a real one.
fn relax_schema(tx: &Tx) {
    let mut triggers = tx
        .sql()
        .prepare("SELECT 'DROP TRIGGER ' || name FROM sqlite_master WHERE type = 'trigger'")
        .expect("query");
    let drops = triggers.query_map([], |row| row.get::<_, String>(0));
    let drops: Result<Vec<_>, _> = drops.expect("rows").collect();
    for drop in drops.expect("names") {
        tx.sql().execute_batch(&drop).expect("drop");
    }
    tx.sql()
        .execute_batch("PRAGMA ignore_check_constraints = ON; PRAGMA defer_foreign_keys = ON")
        .expect("relax");
}
