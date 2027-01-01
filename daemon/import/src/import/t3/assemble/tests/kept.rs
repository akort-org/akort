// SPDX-License-Identifier: AGPL-3.0-only
//! A commit that uses the scan of its preview.

use std::fs;
use std::ops::ControlFlow;
use std::time::Duration;

use akort_proto::v1::{self, AgentState, IssueCode};

use super::logged;
use super::support::*;
use crate::error::Rejection;
use crate::import::source::SourceKind;
use crate::import::source::hooks::t3_reads;
use crate::import::worktree_tests::{commit_req, list_manifest_items, preview_req, stage_req};
use crate::import::{
    Admitted, Keeper, KeptScans, MAX_MIGRATED_THREAD_MESSAGES, StreamRequest, Streamed,
    commit_import, preview_import, scan_keeping, stage_import, stream_snapshot,
};
use crate::storage::Tx;

const KIND: SourceKind = SourceKind::T3Code;

/// A root `r` with a running agent `a`, and a plain root `s`, both in project `p`.
fn source(name: &str) -> Umcode {
    let source = Umcode::new(name);
    for id in ["p", "q"] {
        let sql = "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                   VALUES (?1, 'Project ' || ?1, '/nowhere/' || ?1, '[]', '1', '1')";
        source.main.execute(sql, [id]).unwrap();
    }
    source.root("r");
    source.message("r", "m1", "user", "hi");
    source.agent("r", "r", "a", "running");
    source.root("s");
    source.message("s", "m2", "user", "hello");
    source
}

fn of_host(scans: &KeptScans) -> Keeper<'_> {
    Keeper {
        scans,
        principal: "host",
    }
}

/// Preview and stage; returns the staged manifest.
fn staged(tx: &mut Tx, source: &Umcode, scans: &KeptScans) -> v1::Ref {
    let scan = |reuse| {
        let scan = scan_keeping(of_host(scans), reuse, KIND, source.path(), &source.state.0);
        Admitted::from_scan(scan)
    };
    let preview = preview_import(tx, &preview_req(KIND, source.path()), scan(false)).unwrap();
    let request = stage_req(preview.result.unwrap(), Vec::new());
    let staged = stage_import(tx, &request, scan(true)).unwrap();
    staged.result.unwrap()
}

fn commit(
    tx: &mut Tx,
    source: &Umcode,
    scans: &KeptScans,
    staged: &v1::Ref,
) -> Result<Vec<v1::ImportItem>, Rejection> {
    let request = StreamRequest {
        thread_source_paths: &["thread:r".into(), "thread:s".into()],
        max_messages_per_thread: MAX_MIGRATED_THREAD_MESSAGES,
        first_batch: 1,
        later_batches: 5,
    };
    let mut admitted = Admitted::err(crate::error::invalid());
    let (path, state) = (source.path(), &source.state.0);
    stream_snapshot(
        KIND,
        path,
        state,
        &request,
        Some(of_host(scans)),
        &mut |part| {
            match part {
                Streamed::Scan(scan) => admitted.scan = Ok(*scan),
                Streamed::Threads(batch) => admitted.thread_turns.extend(batch.turns),
            }
            ControlFlow::Continue(())
        },
    )?;
    commit_import(tx, &commit_req(staged.clone()), admitted)?;
    Ok(list_manifest_items(tx, &staged.id))
}

fn reads(source: &Umcode) -> [usize; 2] {
    ["family", "survey"].map(|what| t3_reads(source.path(), what))
}

fn assert_nothing_written(tx: &Tx) {
    assert!(tx.rows::<v1::Mission>().is_empty() && tx.rows::<v1::Project>().is_empty());
}

#[test]
fn one_survey_serves_preview_stage_and_commit_and_new_messages_are_imported() {
    let source = source("kept-once");
    let scans = KeptScans::default();
    with_tx(|tx| {
        let staged = staged(tx, &source, &scans);
        for (thread, id) in [("r", "m3"), ("s", "m4")] {
            source.message(thread, id, "user", "later");
        }
        source.agent("r", "r", "late", "running");
        let sql = "UPDATE orchestration_v2_projection_subagents SET status = 'failed' WHERE subagent_id = 's-a'";
        assert_eq!(source.main.execute(sql, []).unwrap(), 1);

        let items = commit(tx, &source, &scans, &staged).unwrap();
        assert_eq!(reads(&source), [1, 1]);
        assert_eq!(root_texts(tx, "Title r")[..2], ["hi", "later"]);
        assert_eq!(root_texts(tx, "Title s"), ["hello", "later"]);
        assert!(detail(&items, "s").contains("2 messages"));
        let item = items.iter().find(|item| item.source_path == "thread:s");
        assert_eq!(item.unwrap().message_count, Some(2));
        let agents = tx.rows::<v1::Agent>().values();
        let children: Vec<&v1::Agent> = agents.filter(|a| a.parent_id.is_some()).collect();
        assert_eq!(children.len(), 1, "an agent of after the preview stays out");
        assert_eq!(
            children[0].state(),
            AgentState::Failed,
            "its state is fresh"
        );
    });
}

#[test]
fn a_thread_that_changed_since_the_preview_refuses_the_commit() {
    const THREADS: &str = "orchestration_v2_projection_threads";
    let set = |change: &str| format!("UPDATE {THREADS} SET {change} WHERE thread_id = 's'");
    let changes = [
        set("payload_json = json_set(payload_json, '$.settledOverride', 'settled')"),
        set("deleted_at = '9'"),
        set("archived_at = '9'"),
        set("project_id = 'q'"),
        set("payload_json = '{'"),
        format!("DELETE FROM {THREADS} WHERE thread_id = 's'"),
        "UPDATE projection_projects SET workspace_root = '/elsewhere' WHERE project_id = 'p'"
            .to_owned(),
    ];
    for change in changes {
        let source = source("kept-drift");
        let scans = KeptScans::default();
        with_tx(|tx| {
            let staged = staged(tx, &source, &scans);
            assert_eq!(source.main.execute(&change, []).unwrap(), 1, "{change}");
            let refused = commit(tx, &source, &scans, &staged).expect_err(&change);
            assert_eq!(
                refused.code(),
                Some(IssueCode::RevisionConflict),
                "{change}"
            );
            assert_eq!(reads(&source), [1, 1], "{change}");
            assert_nothing_written(tx);
        });
    }
}

#[test]
fn what_cannot_be_read_again_refuses_and_the_next_commit_scans_in_full() {
    let breaks: [fn(&Umcode); 2] = [
        |source| fs::write(source.root.join("fork/orchestration.sqlite"), "garbage").unwrap(),
        |source| {
            let sql =
                "ALTER TABLE orchestration_v2_projection_subagents RENAME COLUMN subagent_id TO x";
            source.main.execute_batch(sql).unwrap();
        },
    ];
    for break_it in breaks {
        let source = source("kept-unread");
        let scans = KeptScans::default();
        with_tx(|tx| {
            let staged = staged(tx, &source, &scans);
            break_it(&source);
            let refused = commit(tx, &source, &scans, &staged).expect_err("unread");
            assert_eq!(refused.code(), Some(IssueCode::SnapshotExpired));
            assert_nothing_written(tx);
        });
    }
}

#[test]
fn without_a_kept_scan_the_commit_scans_in_full_with_the_same_result() {
    let run = |kept_for: Duration| {
        let source = source("kept-miss");
        let scans = KeptScans::new(kept_for);
        let (details, log) = logged(|| {
            with_tx(|tx| {
                let staged = staged(tx, &source, &scans);
                let items = commit(tx, &source, &scans, &staged).unwrap();
                let details = items.iter().map(|item| {
                    let path = item.source_path.clone();
                    (path, item.detail().to_owned(), item.message_count)
                });
                (details.collect::<Vec<_>>(), root_texts(tx, "Title r"))
            })
        });
        (details, reads(&source), log)
    };
    let (kept, once, _) = run(Duration::from_secs(60));
    let (full, each, log) = run(Duration::ZERO);
    assert_eq!(kept, full);
    assert_eq!((once, each), ([1, 1], [3, 3]));
    assert!(log.contains("cause=\"expired\""), "{log}");

    let source = source("kept-forgotten");
    let scans = KeptScans::default();
    with_tx(|tx| {
        let staged = staged(tx, &source, &scans);
        scans.forget("host", source.path());
        let (done, log) = logged(|| commit(tx, &source, &scans, &staged));
        done.expect("commit");
        assert!(log.contains("cause=\"none\""), "{log}");
        assert_eq!(reads(&source), [2, 2]);
    });
}

fn run_sql(conn: &rusqlite::Connection, sql: &str) {
    assert_eq!(conn.execute(sql, []).unwrap(), 1, "{sql}");
}

#[test]
fn a_replaced_database_or_another_actor_is_a_miss() {
    /// Puts a copy of `name` in its place, which has the same rows and another inode.
    fn replace(source: &Umcode, name: &str) {
        let (path, copy) = (source.root.join(name), source.root.join("copy"));
        fs::copy(&path, &copy).unwrap();
        fs::rename(copy, path).unwrap();
    }
    let changes: [fn(&Umcode); 3] = [
        |source| replace(source, "statev2.sqlite"),
        |source| replace(source, "fork/orchestration.sqlite"),
        |source| fs::remove_file(source.root.join("fork/orchestration.sqlite")).unwrap(),
    ];
    for change in changes {
        let source = source("kept-replaced");
        let scans = KeptScans::default();
        with_tx(|tx| {
            let staged = staged(tx, &source, &scans);
            change(&source);
            let (done, log) = logged(|| commit(tx, &source, &scans, &staged));
            done.expect("the full scan finds the same threads");
            assert!(log.contains("cause=\"database_replaced\""), "{log}");
            assert_eq!(reads(&source), [2, 2]);
        });
    }

    let source = source("kept-actor");
    let scans = KeptScans::default();
    with_tx(|tx| drop(staged(tx, &source, &scans)));
    let other = Keeper {
        scans: &scans,
        principal: "other",
    };
    let (path, state) = (source.path(), &source.state.0);
    let (_, log) = logged(|| scan_keeping(other, true, KIND, path, state).unwrap());
    assert!(log.contains("cause=\"other_actor\""), "{log}");
}

#[test]
fn a_root_that_became_a_child_refuses_the_commit() {
    let changes: [fn(&Umcode); 3] = [
        |source| source.member("r", "r", "s"),
        |source| source.sub("late", "r", Some("s"), "running"),
        |source| {
            run_sql(
                &source.main,
                "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json,
                   '$.lineage.parentThreadId', 'r', '$.lineage.relationshipToParent', 'subagent')
                 WHERE thread_id = 's'",
            );
        },
    ];
    for (at, change) in changes.into_iter().enumerate() {
        let source = source("kept-child");
        let scans = KeptScans::default();
        with_tx(|tx| {
            let staged = staged(tx, &source, &scans);
            change(&source);
            let refused = commit(tx, &source, &scans, &staged).expect_err("a child");
            assert_eq!(refused.code(), Some(IssueCode::RevisionConflict), "{at}");
            assert_eq!(reads(&source), [1, 1], "{at}");
            assert_nothing_written(tx);
        });
    }
}

#[test]
fn an_agent_row_that_names_other_threads_refuses_the_commit() {
    for change in ["child_thread_id = 'x'", "thread_id = 's'"] {
        let source = source("kept-agent");
        let scans = KeptScans::default();
        with_tx(|tx| {
            let staged = staged(tx, &source, &scans);
            run_sql(
                &source.main,
                &format!(
                    "UPDATE orchestration_v2_projection_subagents SET {change} WHERE subagent_id = 's-a'"
                ),
            );
            let refused = commit(tx, &source, &scans, &staged).expect_err(change);
            assert_eq!(
                refused.code(),
                Some(IssueCode::RevisionConflict),
                "{change}"
            );
            assert_eq!(reads(&source), [1, 1], "{change}");
            assert_nothing_written(tx);
        });
    }
}

#[test]
fn a_continued_thread_is_first_and_its_new_session_is_owned() {
    let source = source("kept-continued");
    let scans = KeptScans::default();
    with_tx(|tx| {
        drop(staged(tx, &source, &scans));
        run_sql(
            &source.main,
            "UPDATE orchestration_v2_projection_threads SET updated_at = '2030-01-01T00:00:00Z' WHERE thread_id = 's'",
        );
        run_sql(
            &source.main,
            "INSERT INTO orchestration_v2_projection_provider_sessions
               (provider_session_id, thread_id, provider, status, updated_at, payload_json)
             VALUES ('ps', 's', 'codex', 'ready', '9', '{\"nativeSessionId\":\"continued\"}')",
        );
        let request = StreamRequest {
            thread_source_paths: &["thread:r".into(), "thread:s".into()],
            max_messages_per_thread: MAX_MIGRATED_THREAD_MESSAGES,
            first_batch: 1,
            later_batches: 5,
        };
        let (mut scan, mut order) = (None, Vec::new());
        let (path, state, keeper) = (source.path(), &source.state.0, of_host(&scans));
        stream_snapshot(KIND, path, state, &request, Some(keeper), &mut |part| {
            match part {
                Streamed::Scan(found) => scan = Some(found),
                Streamed::Threads(batch) => order.extend(batch.paths),
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(reads(&source), [1, 1]);
        assert_eq!(order, ["thread:s", "thread:r"]);
        let plan = scan.and_then(|scan| scan.migration).unwrap();
        let first = &plan.threads[0];
        assert_eq!(first.native_session_id.as_deref(), Some("continued"));
        assert_eq!(first.provider.as_deref(), Some("codex"));
        let owned = plan.owned_sessions.iter();
        let mut owned = owned.filter(|session| session.native_id == "continued");
        assert!(owned.next().unwrap().owns(SourceKind::Codex));
    });
}

#[test]
fn one_timer_runs_while_a_scan_is_kept() {
    let source = source("kept-timer");
    let scans = KeptScans::default();
    assert!(!scans.arm(), "nothing is kept");
    with_tx(|tx| drop(staged(tx, &source, &scans)));
    assert!(scans.arm());
    assert!(!scans.arm(), "a cache hit starts no second one");
    assert!(scans.evict().is_some());
    assert!(!scans.arm());
    scans.forget("host", source.path());
    assert_eq!(scans.evict(), None);
    assert!(!scans.arm());
}
