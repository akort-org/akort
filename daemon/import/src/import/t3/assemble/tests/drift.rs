// SPDX-License-Identifier: AGPL-3.0-only
//! A source that changes between preview, stage, the commit scan and the load of the selected threads.

use std::fs;

use akort_proto::v1::{self, IssueCode};

use super::logged;
use super::support::*;
use crate::error::Rejection;
use crate::import::source::SourceKind;
use crate::import::worktree_tests::{commit_req, list_manifest_items, preview_req, stage_req};
use crate::import::{Admitted, commit_import, preview_import, stage_import};
use crate::storage::Tx;

const PREVIEW_AGAIN: &str = "Preview the import again.";

/// A root `r` with one message and one agent in project `p`; projects `p` and `q` exist.
fn source(name: &str) -> Umcode {
    let source = Umcode::new(name);
    for id in ["p", "q"] {
        source
            .main
            .execute(
                "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                 VALUES (?1, 'Project ' || ?1, '/nowhere/' || ?1, '[]', '1', '1')",
                [id],
            )
            .unwrap();
    }
    source.root("r");
    source.message("r", "m1", "user", "hi");
    source.agent("r", "r", "a", "completed");
    source.plan("r", &[("n1", "pending", None)]);
    source
}

fn set(source: &Umcode, change: &str) {
    let sql =
        format!("UPDATE orchestration_v2_projection_threads SET {change} WHERE thread_id = 'r'");
    assert_eq!(source.main.execute(&sql, []).unwrap(), 1);
}

fn set_plan(source: &Umcode, id: &str, payload: &str) {
    let sql = format!(
        "UPDATE orchestration_v2_projection_plans SET payload_json = {payload} WHERE plan_id = ?1"
    );
    assert_eq!(source.main.execute(&sql, [id]).unwrap(), 1);
}

fn preview(tx: &mut Tx, source: &Umcode) -> v1::Ref {
    let request = preview_req(SourceKind::T3Code, source.path());
    let preview = preview_import(tx, &request, Admitted::from_scan(source.scan()));
    preview.unwrap().result.unwrap()
}

fn stage(tx: &mut Tx, source: &Umcode, manifest: &v1::Ref) -> Result<v1::Ref, Rejection> {
    let request = stage_req(manifest.clone(), Vec::new());
    let staged = stage_import(tx, &request, Admitted::from_scan(source.scan()))?;
    Ok(staged.result.unwrap())
}

/// Commits with `between` run after the commit scan and before the load of the selected threads.
fn commit(
    tx: &mut Tx,
    source: &Umcode,
    staged: v1::Ref,
    between: impl FnOnce(),
) -> Result<Vec<v1::ImportItem>, Rejection> {
    let items = list_manifest_items(tx, &staged.id);
    let scan = Admitted::from_scan(source.scan());
    between();
    let admitted = Admitted {
        thread_turns: source.load_selected(&items)?,
        ..scan
    };
    let id = staged.id.clone();
    commit_import(tx, &commit_req(staged), admitted)?;
    Ok(list_manifest_items(tx, &id))
}

fn assert_refused<T>(tx: &Tx, result: Result<T, Rejection>, code: IssueCode, part: &str) {
    let rejection = result.err().expect("a refusal");
    assert_eq!(rejection.code(), Some(code));
    let reason = &rejection
        .issue()
        .provider
        .as_ref()
        .expect("reason")
        .reason_code;
    assert!(
        reason.contains(part) && reason.ends_with(PREVIEW_AGAIN),
        "{reason}"
    );
    assert!(tx.rows::<v1::Mission>().is_empty() && tx.rows::<v1::Project>().is_empty());
    assert!(tx.rows::<v1::Agent>().is_empty() && tx.rows::<v1::PlanNode>().is_empty());
}

#[test]
fn a_thread_that_changes_its_project_between_two_reads_refuses_the_commit() {
    // Between the commit scan and the load, and between preview and the commit scan.
    for late in [true, false] {
        let source = source("moved");
        with_tx(|tx| {
            let manifest = preview(tx, &source);
            let staged = stage(tx, &source, &manifest).unwrap();
            let moved = || set(&source, "project_id = 'q'");
            if !late {
                moved();
            }
            let result = commit(tx, &source, staged.clone(), || {
                if late {
                    moved();
                }
            });
            assert_refused(
                tx,
                result,
                IssueCode::RevisionConflict,
                "moved to another project",
            );

            set(&source, "project_id = 'p'");
            commit(tx, &source, staged, || {}).expect("the same commit works once it is back");
        });
    }
}

#[test]
fn a_harmless_change_takes_mission_transcript_and_tree_from_one_snapshot() {
    let source = source("renamed");
    with_tx(|tx| {
        let manifest = preview(tx, &source);
        let staged = stage(tx, &source, &manifest).unwrap();
        let items = commit(tx, &source, staged, || {
            set(&source, "title = 'Renamed', updated_at = '9'");
            source.message("r", "m2", "user", "later");
        })
        .unwrap();
        let missions = tx.rows::<v1::Mission>().values();
        let titles: Vec<&str> = missions.map(|mission| mission.title.as_str()).collect();
        assert_eq!(titles, ["Renamed"]);
        assert_eq!(root_texts(tx, "Renamed")[..2], ["hi", "later"]);
        assert!(detail(&items, "r").starts_with("2 messages · 1 agent · plan 1 node"));
        let item = items.iter().find(|item| item.source_path == "thread:r");
        assert_eq!(item.unwrap().title(), "Renamed");
    });
}

#[test]
fn a_part_that_becomes_unreadable_after_the_preview_refuses_stage_and_commit() {
    type Break = fn(&Umcode);
    let cases: [(&str, Break); 8] = [
        ("fork", |source| {
            fs::write(source.root.join("fork/orchestration.sqlite"), "garbage").unwrap();
        }),
        ("settings", |source| {
            fs::write(source.root.join("settings.json"), "{ broken").unwrap();
        }),
        ("subagents", |source| {
            source
                .main
                .execute_batch(
                    "ALTER TABLE orchestration_v2_projection_subagents RENAME COLUMN thread_id TO x;",
                )
                .unwrap();
        }),
        ("proposed plan", |source| {
            set_plan(
                source,
                "pp-r",
                "json_object('markdown', hex(zeroblob(3000000)))",
            );
        }),
        ("native todos", |source| set_plan(source, "list", "'{'")),
        ("oversized links", |source| {
            set(
                source,
                "payload_json = json_set(payload_json, '$.x', hex(zeroblob(3000000)))",
            );
        }),
        ("broken payload", |source| set(source, "payload_json = '{'")),
        ("malformed links", |source| {
            set(
                source,
                "payload_json = json_set(payload_json, '$.pullRequests', 7)",
            );
        }),
    ];
    let source = |name: &str| {
        let source = source(name);
        source.pr("r", 1, "open");
        source.proposed_plan("r", "Plan R");
        source
            .main
            .execute_batch(
                "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, node_id, kind, status, payload_json)
                 VALUES ('list', 'r', 'n', 'todo_list', 'active', '{\"steps\":[]}')",
            )
            .unwrap();
        source
    };
    for (name, break_it) in cases {
        for at in ["stage", "commit scan", "load"] {
            // The load reads no settings.
            if (name, at) == ("settings", "load") {
                continue;
            }
            let source = source(name);
            with_tx(|tx| {
                let manifest = preview(tx, &source);
                if at == "stage" {
                    break_it(&source);
                    let result = stage(tx, &source, &manifest);
                    return assert_refused(
                        tx,
                        result,
                        IssueCode::SnapshotExpired,
                        "could not be read",
                    );
                }
                let staged = stage(tx, &source, &manifest).unwrap();
                if at == "commit scan" {
                    break_it(&source);
                }
                let result = commit(tx, &source, staged, || {
                    if at == "load" {
                        break_it(&source);
                    }
                });
                assert_refused(tx, result, IssueCode::SnapshotExpired, "could not be read");
            });
        }
        // What the preview already showed as unread does not block.
        let source = source(name);
        break_it(&source);
        with_tx(|tx| {
            let manifest = preview(tx, &source);
            let staged = stage(tx, &source, &manifest).unwrap();
            commit(tx, &source, staged, || {}).expect(name);
            assert_eq!(tx.rows::<v1::Mission>().len(), 1);
        });
    }
}

#[test]
fn an_unread_part_of_the_preview_never_hides_another_that_breaks_later() {
    let source = source("masked");
    source.proposed_plan("r", "Plan R");
    source
        .main
        .execute_batch(
            "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, node_id, kind, status, payload_json)
             VALUES ('list', 'r', 'n', 'todo_list', 'active', '{')",
        )
        .unwrap();
    with_tx(|tx| {
        let manifest = preview(tx, &source);
        let staged = stage(tx, &source, &manifest).expect("the unread list was shown");
        set_plan(&source, "pp-r", "'{'");
        let result = commit(tx, &source, staged, || {});
        assert_refused(tx, result, IssueCode::SnapshotExpired, "could not be read");
    });
}

#[test]
fn a_withdrawn_plan_leaves_no_trace_in_the_committed_item() {
    let source = Umcode::new("withdrawn");
    source.root("r");
    source.message("r", "m1", "user", "hi");
    source.proposed_plan("r", "Plan R");
    with_tx(|tx| {
        let manifest = preview(tx, &source);
        let shown = list_manifest_items(tx, &manifest.id);
        assert!(
            shown
                .iter()
                .any(|item| item.detail().contains("proposed plan"))
        );
        let staged = stage(tx, &source, &manifest).unwrap();
        source
            .main
            .execute_batch("UPDATE orchestration_v2_projection_plans SET status = 'superseded'")
            .unwrap();
        source.message("r", "m2", "user", "again");
        let items = commit(tx, &source, staged, || {}).unwrap();
        let item = items.iter().find(|item| item.source_path == "thread:r");
        let item = item.expect("item");
        assert!(
            !item.detail().contains("proposed plan"),
            "{}",
            item.detail()
        );
        assert_eq!(item.message_count, Some(2));
    });
}

#[test]
fn a_selected_root_that_is_gone_at_commit_is_counted_and_shown_in_its_item() {
    for late in [false, true] {
        let source = source("gone");
        source.root("stays");
        source.message("stays", "m9", "user", "here");
        with_tx(|tx| {
            let manifest = preview(tx, &source);
            let staged = stage(tx, &source, &manifest).unwrap();
            let archive = || set(&source, "archived_at = '9'");
            if !late {
                archive();
            }
            let (items, log) = logged(|| {
                commit(tx, &source, staged, || {
                    if late {
                        archive();
                    }
                })
            });
            let items = items.unwrap();
            assert_eq!(
                detail(&items, "r"),
                "No longer among the listed Umcode threads, so not imported"
            );
            assert!(
                log.contains("reason=\"umcode_root_vanished\" count=1"),
                "{log}"
            );
            assert_eq!(tx.rows::<v1::Mission>().len(), 1);
        });
    }
}

#[test]
fn a_selected_root_that_is_gone_at_stage_is_shown_in_its_item() {
    let source = source("gone-at-stage");
    with_tx(|tx| {
        let manifest = preview(tx, &source);
        set(&source, "archived_at = '9'");
        let (staged, log) = logged(|| stage(tx, &source, &manifest).unwrap());
        let items = list_manifest_items(tx, &staged.id);
        assert_eq!(
            detail(&items, "r"),
            "No longer among the listed Umcode threads, so not imported"
        );
        assert!(
            log.contains("reason=\"umcode_root_vanished\" count=1"),
            "{log}"
        );
    });
}

#[test]
fn a_cut_root_transcript_is_told_with_and_without_a_tree() {
    let source = Umcode::new("root-cut");
    for id in ["plain", "tree"] {
        source.root(id);
        source
            .main
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 501)
                   INSERT INTO orchestration_v2_projection_messages
                     (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
                   SELECT ?1 || i, ?1, 'user', 0, printf('%06d', i), '1', json_object('text', 'q' || i) FROM n",
                [id],
            )
            .unwrap();
    }
    source.agent("tree", "tree", "a", "completed");
    with_tx(|tx| {
        let (_, log) = logged(|| source.import(tx, &[]));
        for id in ["plain", "tree"] {
            let texts = root_texts(tx, &format!("Title {id}"));
            assert_eq!((texts.len(), texts[0].as_str()), (501, "q2"));
            let told = texts[500]
                .matches("1 earlier message not imported.")
                .count();
            assert_eq!(told, 1, "{}", texts[500]);
        }
        let cut = "reason=\"umcode_root_messages_capped\" found=1002 kept=1000";
        assert!(log.contains(cut), "{log}");
    });
}

#[test]
fn a_candidate_cut_leaves_the_marker_even_when_few_roots_are_importable() {
    let source = Umcode::new("candidates");
    source
        .main
        .execute_batch(
            r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1005)
               INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
                 default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
               SELECT 't' || i, 'p', 'T', 'claude', 'full', 'default', '1', '9',
                 json_object('lineage', json_object('rootThreadId', 't' || i)) FROM n;"#,
        )
        .unwrap();
    source.message("t1", "m", "user", "hi");
    let (scanned, log) = logged(|| source.scan().unwrap());
    assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
    let marker = scanned.items.last().unwrap();
    let path = format!("{}#skipped:over_limit:1", source.path());
    assert_eq!((marker.skipped, &marker.source_path), (true, &path));
    assert!(log.contains("umcode_threads_capped"), "{log}");
}

#[test]
fn the_roots_of_one_import_share_a_byte_budget_and_say_what_was_cut() {
    let source = Umcode::new("root-bytes");
    let ids: Vec<String> = (0..250).map(|n| format!("t{n:03}")).collect();
    source.main.execute_batch("BEGIN").unwrap();
    for id in &ids {
        source.root(id);
        source.message(id, &format!("m-{id}"), "user", "hi");
    }
    source
        .main
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 12)
               INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
               SELECT 'big' || i, 't000', 'user', 0, 'n' || printf('%06d', i), '1',
                 json_object('text', replace(printf('%.*c', 30000, 'x'), 'x', 'w ')) FROM n;
             COMMIT;",
        )
        .unwrap();
    let paths: Vec<String> = ids.iter().map(|id| format!("thread:{id}")).collect();
    let (loaded, log) = logged(|| source.load_paths(&paths).unwrap());
    let bytes = |turns: &crate::import::source::LoadedThreadTurns| -> usize {
        turns.turns.iter().map(|turn| turn.text.len()).sum()
    };
    let big = &loaded["thread:t000"];
    // 128 MiB / 250 roots = 524,288 bytes: eight messages of just under 60,000 bytes.
    assert!(bytes(big) <= 524_288 + 64, "{}", bytes(big));
    assert_eq!(big.turns.len(), 9);
    assert_eq!(big.turns[8].text, "5 earlier messages not imported.");
    assert_eq!(loaded["thread:t001"].turns.len(), 1);
    assert!(log.contains("umcode_root_bytes_capped"), "{log}");
    assert_eq!(
        source.load("t000").turns.len(),
        13,
        "a single root has room"
    );
}
