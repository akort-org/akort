use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;

use super::super::{
    BaselineChange, Basis, BumpObservation, ContractBump, DepUpdate, IntentClaim, Locator,
    NeedsReconcile, Plan, Proof, ReconcileReason, SpeculativeDep,
};
use super::*;
use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::error::invalid;

struct StateDir(PathBuf);

impl StateDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-pipelining-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Path) -> Arc<AkortDaemon> {
    AkortDaemon::open(DaemonConfig::new(dir)).expect("open daemon")
}

async fn write(
    daemon: &AkortDaemon,
    body: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
) -> Result<(), Rejection> {
    daemon.host(body).await.expect("host")
}

fn mirrored(daemon: &AkortDaemon) -> PipeliningState {
    daemon.read(|state| state.internal.pipelining.as_ref().clone())
}

async fn stored(daemon: &AkortDaemon) -> PipeliningState {
    daemon
        .host(|tx| Ok(load(tx.sql()).expect("load")))
        .await
        .expect("host")
        .expect("read")
}

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn dep(state: ReconcileState) -> SpeculativeDep {
    SpeculativeDep {
        base_sha: sha('1'),
        consumed_contracts: BTreeMap::from([("api".to_owned(), 1)]),
        final_sha: Some(sha('1')),
        proof: Some(Proof {
            upstream_sha: sha('1'),
            tip: sha('2'),
        }),
        bump: None,
        state,
    }
}

fn needs() -> NeedsReconcile {
    NeedsReconcile {
        reason: ReconcileReason::Conflict,
        detail: "both edited".to_owned(),
        paths: vec!["src/a b.rs".to_owned()],
        paths_total: 7,
        bumped_contracts: bumps(),
    }
}

fn bumps() -> Vec<ContractBump> {
    vec![ContractBump {
        name: "api".to_owned(),
        consumed: 1,
        published: 2,
    }]
}

fn baseline() -> ReconcileBaseline {
    ReconcileBaseline {
        sha: sha('5'),
        conflicts: vec!["bin/logo.png".to_owned()],
    }
}

fn a_move() -> Move {
    Move {
        repo_root: "/repo".to_owned(),
        worktree_path: "/repo-lane".to_owned(),
        branch: "lane".to_owned(),
        old_tip: sha('2'),
        new_tip: sha('3'),
        plan: Plan {
            updates: vec![DepUpdate {
                prerequisite_id: "p1".to_owned(),
                basis: Basis {
                    locator: Some(Locator::Branch("lane".to_owned())),
                    base_sha: sha('1'),
                    final_sha: Some(sha('4')),
                    adopted_at: Some(sha('6')),
                    baseline: Some(baseline()),
                },
                state: ReconcileState::Reconciled {
                    reconciled_sha: sha('3'),
                },
                proof: None,
                acknowledged: Some(BumpObservation {
                    bumps: bumps(),
                    observed_tip: sha('2'),
                }),
            }],
            baseline: Some(BaselineChange::Set(baseline())),
        },
        intent: Some(IntentClaim {
            key: "reconcile:n:1".to_owned(),
            generation: 2,
        }),
    }
}

fn seed(tx: &mut Tx) -> Result<(), Rejection> {
    put_edge_policy(tx, "p1->n", UnlockOn::CodeReady)?;
    put_mark(
        tx,
        "p1",
        CodeReady {
            code_ready: true,
            sha: sha('1'),
            branch: Some("p1-branch".to_owned()),
            final_sha: None,
        },
    )?;
    let pending = SpeculativeDep {
        final_sha: None,
        proof: None,
        bump: Some(BumpObservation {
            bumps: bumps(),
            observed_tip: sha('2'),
        }),
        ..dep(ReconcileState::None)
    };
    let reconciled = ReconcileState::Reconciled {
        reconciled_sha: sha('3'),
    };
    put_upstream(tx, "n", "p0", Upstream::AfterDone)?;
    put_upstream(tx, "n", "p1", Upstream::Speculative(pending))?;
    for (prerequisite, state) in [
        ("p2", ReconcileState::Clean),
        ("p3", reconciled),
        ("p4", ReconcileState::NeedsReconcile(needs())),
    ] {
        put_upstream(tx, "n", prerequisite, Upstream::Speculative(dep(state)))?;
    }
    put_baseline(tx, "n", baseline())?;
    open_move(tx, "n", a_move())
}

#[tokio::test]
async fn every_row_shape_survives_a_reopen() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    write(&daemon, seed).await.expect("seed");
    let before = mirrored(&daemon);
    assert_eq!(before.upstreams["n"].len(), 5);
    assert_eq!(before.moves["n"], a_move());
    assert_eq!(stored(&daemon).await, before);
    let in_snapshot = daemon.read(|state| {
        serde_json::to_value(&state.internal)
            .expect("snapshot")
            .get("pipelining")
            .is_some()
    });
    assert!(!in_snapshot, "SQL holds the only durable copy");
    daemon.shutdown();
    drop(daemon);

    let reopened = open(&dir.0);
    assert_eq!(mirrored(&reopened), before);
    reopened.shutdown();
}

#[tokio::test]
async fn updates_replace_and_removals_delete_both_copies() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    write(&daemon, seed).await.expect("seed");
    write(&daemon, |tx| {
        put_edge_policy(tx, "p1->n", UnlockOn::Verified)?;
        put_upstream(
            tx,
            "n",
            "p4",
            Upstream::Speculative(dep(ReconcileState::Clean)),
        )?;
        close_move(tx, "n")?;
        close_move(tx, "n")
    })
    .await
    .expect("update");
    let updated = mirrored(&daemon);
    assert!(updated.edge_policies.is_empty() && updated.moves.is_empty());
    assert_eq!(
        updated.upstream("n", "p4"),
        Some(&Upstream::Speculative(dep(ReconcileState::Clean)))
    );
    assert_eq!(stored(&daemon).await, updated);

    write(&daemon, |tx| remove_nodes(tx, &ids(&["p1", "absent"])))
        .await
        .expect("remove a prerequisite");
    let trimmed = mirrored(&daemon);
    assert!(trimmed.nodes.is_empty());
    assert_eq!(trimmed.upstreams["n"].len(), 4);
    assert_eq!(stored(&daemon).await, trimmed);

    write(&daemon, |tx| {
        put_edge_policy(tx, "e1", UnlockOn::CodeReady)?;
        put_edge_policy(tx, "e2", UnlockOn::CodeReady)?;
        remove_edge_policies(tx, &ids(&["e1", "absent"]))?;
        remove_nodes(tx, &ids(&["n"]))
    })
    .await
    .expect("remove the dependent");
    let left = mirrored(&daemon);
    let expected = PipeliningState {
        edge_policies: BTreeMap::from([("e2".to_owned(), UnlockOn::CodeReady)]),
        ..Default::default()
    };
    assert_eq!(left, expected);
    assert_eq!(stored(&daemon).await, expected);
    daemon.shutdown();
}

#[tokio::test]
async fn a_rejected_tx_or_savepoint_restores_both_copies() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    let rejected = write(&daemon, |tx| {
        seed(tx)?;
        assert!(!tx.internal_ref().pipelining.is_empty());
        Err(invalid())
    })
    .await;
    assert!(rejected.is_err());
    assert_eq!(mirrored(&daemon), PipeliningState::default());
    assert_eq!(stored(&daemon).await, PipeliningState::default());

    write(&daemon, |tx| {
        put_edge_policy(tx, "kept", UnlockOn::CodeReady)?;
        let undone = tx
            .savepoint(|tx| -> Result<(), DaemonError> {
                seed(tx)?;
                Err(invalid().into())
            })
            .expect("savepoint");
        assert!(undone.is_err());
        Ok(())
    })
    .await
    .expect("commit");
    let left = mirrored(&daemon);
    assert_eq!(left.edge_policies.len(), 1);
    assert!(left.nodes.is_empty() && left.upstreams.is_empty() && left.moves.is_empty());
    assert_eq!(stored(&daemon).await, left);
    daemon.shutdown();
}

#[tokio::test]
async fn a_second_move_and_a_constraint_violation_are_refused() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    write(&daemon, seed).await.expect("seed");
    let before = mirrored(&daemon);
    let second = write(&daemon, |tx| open_move(tx, "n", a_move()))
        .await
        .expect_err("one move at a time");
    assert_eq!(second.code(), Some(akort_proto::v1::IssueCode::GateBlocked));
    let dishonest = SpeculativeDep {
        final_sha: Some(sha('9')),
        ..dep(ReconcileState::Clean)
    };
    write(&daemon, |tx| {
        put_upstream(tx, "n", "p1", Upstream::Speculative(dishonest))
    })
    .await
    .expect_err("clean means the final sha is the base");
    assert_eq!(mirrored(&daemon), before);
    assert_eq!(stored(&daemon).await, before);
    daemon.shutdown();
}

#[test]
fn load_fails_closed_on_an_undecodable_row() {
    let sha = sha('1');
    let speculative = format!(
        "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha,
            consumed_contracts, state, bump_json, needs_json) VALUES ('n', 'p', 'speculative', '{sha}'"
    );
    for (table, insert) in [
        (
            "plan_edge_policies",
            "INSERT INTO plan_edge_policies VALUES ('bad', 'someday')".to_owned(),
        ),
        (
            "node_upstreams",
            "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition)
             VALUES ('n', 'p', 'maybe')"
                .to_owned(),
        ),
        (
            "node_upstreams",
            format!(
                "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha)
                 VALUES ('n', 'p', 'after_done', '{sha}')"
            ),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{', 'none', NULL, NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'done', NULL, NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'none', '[]', NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'needs_reconcile', NULL, '{{\"reason\":\"x\"}}')"),
        ),
        (
            "node_reconcile_baselines",
            format!("INSERT INTO node_reconcile_baselines VALUES ('n', '{sha}', '{{}}')"),
        ),
        (
            "node_reconcile_moves",
            format!(
                "INSERT INTO node_reconcile_moves
                 VALUES ('n', '/r', '/w', 'b', '{sha}', '{}', '{{}}')",
                "2".repeat(40)
            ),
        ),
    ] {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(include_str!(
            "../../../migrations/0019_speculative_pipelining.sql"
        ))
        .expect("schema");
        assert_eq!(load(&conn).expect("empty"), PipeliningState::default());
        conn.execute_batch("PRAGMA ignore_check_constraints = ON")
            .expect("allow corruption");
        conn.execute_batch(&insert).expect("corrupt row");
        let error = load(&conn).expect_err(&insert).to_string();
        assert!(
            error.starts_with(&format!("undecodable {table} row")),
            "{insert}: {error}"
        );
    }
}

#[tokio::test]
async fn an_undecodable_row_refuses_to_open_the_daemon() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    write(&daemon, |tx| {
        seed(tx)?;
        tx.sql()
            .execute(
                "UPDATE node_upstreams SET consumed_contracts = '{' WHERE prerequisite_id = 'p2'",
                [],
            )
            .expect("corrupt");
        Ok(())
    })
    .await
    .expect("seed");
    daemon.shutdown();
    drop(daemon);
    let error = AkortDaemon::open(DaemonConfig::new(&dir.0))
        .err()
        .expect("fails closed");
    assert!(
        error
            .to_string()
            .contains("undecodable node_upstreams row n/p2")
    );
}

#[tokio::test]
async fn nothing_is_written_after_sqlite_ends_the_transaction() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    let outcome = daemon
        .host(|tx| {
            let fatal = tx.savepoint(|tx| -> Result<(), DaemonError> {
                tx.sql().execute_batch("ROLLBACK")?;
                Ok(())
            });
            assert!(fatal.is_err(), "the savepoint is gone");
            for refused in [
                put_edge_policy(tx, "leaked", UnlockOn::CodeReady),
                put_baseline(tx, "leaked", baseline()),
                open_move(tx, "leaked", a_move()),
            ] {
                assert!(refused.is_err(), "it would autocommit");
            }
            Ok(())
        })
        .await;
    assert!(outcome.is_err(), "the writer refuses to commit");
    assert_eq!(mirrored(&daemon), PipeliningState::default());
    assert_eq!(stored(&daemon).await, PipeliningState::default());
    daemon.shutdown();
}

#[tokio::test]
async fn a_removal_that_fails_part_way_leaves_both_copies_equal() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    write(&daemon, |tx| {
        seed(tx)?;
        tx.sql()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE DELETE ON node_reconcile_baselines
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .expect("trigger");
        Ok(())
    })
    .await
    .expect("seed");
    write(&daemon, |tx| {
        remove_nodes(tx, &ids(&["n", "p1"])).expect_err("the baseline delete fails");
        Ok(())
    })
    .await
    .expect("the caller swallowed the error");
    let left = mirrored(&daemon);
    assert!(left.upstreams.is_empty() && left.baselines.contains_key("n"));
    assert_eq!(stored(&daemon).await, left);
    daemon.shutdown();
}

#[tokio::test]
async fn an_explicit_verified_row_is_removed_with_its_edge() {
    let dir = StateDir::new();
    let daemon = open(&dir.0);
    let rows = daemon
        .host(|tx| {
            tx.sql()
                .execute_batch("INSERT INTO plan_edge_policies VALUES ('e', 'verified')")
                .expect("legal row");
            remove_edge_policies(tx, &ids(&["e"]))?;
            Ok(tx
                .sql()
                .query_row("SELECT COUNT(*) FROM plan_edge_policies", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("count"))
        })
        .await
        .expect("host")
        .expect("removed");
    assert_eq!(rows, 0);
    daemon.shutdown();
}
