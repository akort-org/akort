// SPDX-License-Identifier: AGPL-3.0-only
//! Every part that is not read is shown to the user.

use std::fs;

use super::logged;
use super::support::*;
use crate::error::Rejection;
use crate::import::snapshots::{MAX_SNAPSHOT_DB_BYTES, T3_DB, scan};
use crate::import::source::SourceKind;
use crate::import::worktree_tests::{commit_req, list_manifest_items, preview_req, stage_req};
use crate::import::{Admitted, commit_import, preview_import, stage_import};
use crate::storage::Tx;
use akort_proto::v1;

const FORK_TITLE: &str = "Umcode plan, todos and roles could not be read";

#[test]
fn an_oversized_wal_gives_one_reason_at_preview_stage_and_commit() {
    for db in [T3_DB, "fork/orchestration.sqlite"] {
        let mut source = Umcode::new("wal");
        source.root("r");
        source.message("r", "m", "user", "hi");
        for conn in [&source.main, &source.fork] {
            conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        }
        let memory = || rusqlite::Connection::open_in_memory().unwrap();
        drop(std::mem::replace(&mut source.main, memory()));
        drop(std::mem::replace(&mut source.fork, memory()));
        let wal = source.root.join(format!("{db}-wal"));
        let unsaved = || {
            let file = fs::File::create(&wal).unwrap();
            file.set_len(MAX_SNAPSHOT_DB_BYTES + 1).unwrap();
        };
        let saved = || fs::remove_file(&wal).unwrap();
        let reason = |rejection: &Rejection| {
            let issue = rejection.issue();
            let provider = issue.provider.clone().expect("a visible reason");
            (issue.code, provider.reason_code)
        };

        with_tx(|tx| {
            let request = preview_req(SourceKind::T3Code, source.path());
            unsaved();
            let refused = preview_import(tx, &request, Admitted::from_scan(source.scan()));
            let expected = reason(&refused.unwrap_err());
            assert!(expected.1.starts_with("Umcode closed without saving"));
            saved();

            let preview = preview_import(tx, &request, Admitted::from_scan(source.scan()));
            let manifest = preview.unwrap().result.unwrap();
            let request = stage_req(manifest.clone(), Vec::new());
            unsaved();
            let refused = stage_import(tx, &request, Admitted::from_scan(source.scan()));
            assert_eq!(reason(&refused.unwrap_err()), expected, "{db} at stage");
            saved();

            let staged = stage_import(tx, &request, Admitted::from_scan(source.scan()));
            let request = commit_req(staged.unwrap().result.unwrap());
            let items = list_manifest_items(tx, &manifest.id);
            unsaved();
            let refused = commit_import(tx, &request, source.admit_commit(&items));
            assert_eq!(reason(&refused.unwrap_err()), expected, "{db} at commit");
            saved();
            commit_import(tx, &request, source.admit_commit(&items)).unwrap();
        });
    }
}

#[test]
fn an_unreadable_fork_and_a_bare_database_file_leave_a_marker() {
    let source = Umcode::new("markers");
    source.root("r");
    source.message("r", "m", "user", "hi");
    fs::write(source.root.join("fork/orchestration.sqlite"), "garbage").unwrap();
    let file = source.root.join(T3_DB);
    let bare = || scan(SourceKind::T3Code, file.to_str().unwrap(), &source.state.0);
    for (scanned, reason) in [
        (logged(|| source.scan()), "umcode_fork_unreadable"),
        (logged(bare), "umcode_no_state_dir"),
    ] {
        let (scanned, log) = scanned;
        let scanned = scanned.unwrap();
        assert!(log.contains(reason), "{log}");
        let marker = scanned.items.last().unwrap();
        assert!(marker.skipped);
        let plan = scanned.migration.unwrap();
        assert_eq!(plan.item_meta[&marker.source_path].title, FORK_TITLE);
        assert_eq!(plan.threads[0].detail, "claude · 1 messages");
    }
    fs::remove_dir_all(source.root.join("fork")).unwrap();
    let (scanned, log) = logged(|| source.scan().unwrap());
    assert!(scanned.migration.unwrap().markers.is_empty());
    assert!(!log.contains("umcode_"), "{log}");
}

#[test]
fn threads_over_the_limit_leave_a_marker_with_their_number() {
    let source = Umcode::new("limit");
    for n in 0..253 {
        let id = format!("t{n:03}");
        source.root(&id);
        source.message(&id, &format!("m{n}"), "user", "hi");
    }
    let (scanned, log) = logged(|| source.scan().unwrap());
    let marker = scanned.items.last().unwrap();
    assert!(marker.skipped);
    let path = format!("{}#skipped:over_limit:3", source.path());
    assert_eq!(marker.source_path, path);
    assert_eq!(scanned.migration.unwrap().threads.len(), 250);
    assert_eq!(log.matches("umcode_threads_capped").count(), 1, "{log}");
}

#[test]
fn a_plan_over_the_read_limit_says_that_its_findings_were_not_read() {
    let source = Umcode::new("huge-plan");
    source.root("r");
    source.message("r", "m", "user", "hi");
    let ids: Vec<String> = (0..1_001).map(|n| format!("n{n}")).collect();
    let nodes: Vec<_> = ids
        .iter()
        .map(|id| (id.as_str(), "pending", None))
        .collect();
    source.fork.execute_batch("BEGIN").unwrap();
    source.plan("r", &nodes);
    source.finding("r", 1, Some("n0"));
    source.fork.execute_batch("COMMIT").unwrap();
    with_tx(|tx| {
        let (imported, log) = logged(|| source.import(tx, &[]));
        let detail = "1 messages · plan 1001 nodes (0 imported) · findings not read · claude";
        assert_eq!(imported.details("r"), (detail, detail));
        assert!(log.contains("umcode_findings_unread"), "{log}");
        assert!(log.contains("umcode_plan_damaged"), "{log}");
        let agents = tx.rows::<v1::Agent>();
        let texts = transcript(tx, agents.values().next().unwrap()).concat();
        assert!(texts.contains("Its findings were neither read nor counted."));
    });
}

/// Without an index the statement is refused; with an unknown table shape it fails.
#[test]
fn an_unreadable_subagent_table_is_shown_and_the_thread_keeps_its_messages() {
    let no_index = "DROP INDEX orchestration_v2_projection_subagents_thread_idx;
         DROP INDEX orchestration_v2_projection_subagents_settled_idx;
         DROP INDEX orchestration_v2_projection_subagents_routable_idx;";
    let no_column =
        "ALTER TABLE orchestration_v2_projection_subagents RENAME COLUMN thread_id TO parent_id;";
    for (damage, reason) in [
        (no_index, "umcode_query_refused"),
        (no_column, "umcode_query_failed"),
    ] {
        let source = Umcode::new("unread");
        source.root("r");
        source.message("r", "m", "user", "hi");
        source.agent("r", "r", "a", "completed");
        source.main.execute_batch(damage).unwrap();
        with_tx(|tx| {
            let (imported, log) = logged(|| source.import(tx, &[]));
            let detail = "1 messages · agents not read · claude";
            assert_eq!(imported.details("r"), (detail, detail));
            let warned = format!("reason=\"{reason}\" query=\"thread_subagents\"");
            assert!(log.contains(&warned), "{warned}: {log}");
            let agents: Vec<_> = tx.rows::<v1::Agent>().values().collect();
            assert_eq!(agents.len(), 1, "no child agent");
            let texts = transcript(tx, agents[0]);
            assert_eq!((texts.len(), texts[0].as_str()), (2, "hi"));
            assert!(texts[1].contains("Agents could not be read."), "{texts:?}");
        });
    }
}

#[test]
fn a_tree_keeps_the_worktree_text_a_thread_without_one_shows() {
    let source = Umcode::new("worktree");
    let lost = "/home/u/.t3/worktrees/app/t3-0123456789abcdef";
    source
        .main
        .execute(
            "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
             VALUES ('p', 'App', ?1, '[]', '1', '1')",
            [lost],
        )
        .unwrap();
    for id in ["plain", "tree"] {
        source.root(id);
        source.message(id, &format!("m-{id}"), "user", "hi");
    }
    source.agent("tree", "tree", "a", "completed");
    with_tx(|tx| {
        let imported = source.import(tx, &[]);
        let plain = format!("claude · 1 messages · {lost}");
        assert_eq!(imported.details("plain"), (plain.as_str(), plain.as_str()));
        let tree = format!("1 messages · 1 agent · {lost} · claude");
        assert_eq!(imported.details("tree"), (tree.as_str(), tree.as_str()));
    });
}

fn root_texts(tx: &Tx, title: &str) -> Vec<String> {
    let missions = tx.rows::<v1::Mission>().values();
    let mission = missions.clone().find(|m| m.title == title).unwrap();
    transcript(tx, tx.get::<v1::Agent>(&mission.root_id).unwrap())
}

#[test]
fn a_proposed_plan_alone_is_listed_and_imported() {
    let source = Umcode::new("proposed");
    for id in ["empty", "talk", "blank"] {
        source.root(id);
    }
    source.message("talk", "m", "user", "hi");
    source.proposed_plan("empty", "Plan E");
    source.proposed_plan("talk", "Plan T");
    source.proposed_plan("blank", "  ");
    with_tx(|tx| {
        let imported = source.import(tx, &[]);
        assert_eq!(
            titles(&imported.previewed, "thread"),
            ["Title empty", "Title talk"]
        );
        for (id, messages, before, plan) in [("empty", 0, 0, "Plan E"), ("talk", 1, 1, "Plan T")] {
            let detail = format!("{messages} messages · proposed plan · claude");
            assert_eq!(imported.details(id), (detail.as_str(), detail.as_str()));
            let texts = root_texts(tx, &format!("Title {id}"));
            assert_eq!((texts.len(), texts[before].as_str()), (before + 2, plan));
            assert!(texts[before + 1].contains("Its proposed plan is above."));
        }
    });
}

#[test]
fn a_skipped_content_notice_is_imported_and_never_counted_as_a_message() {
    const NOTICE: &str = "1 message could not be read, so not imported.";
    let source = Umcode::new("notice");
    for id in ["plain", "tree"] {
        source.root(id);
        source.message(id, &format!("bad-{id}"), "user", "x");
    }
    source
        .main
        .execute_batch("UPDATE orchestration_v2_projection_messages SET payload_json = 'broken';")
        .unwrap();
    source.agent("tree", "tree", "a", "completed");
    with_tx(|tx| {
        let imported = source.import(tx, &[]);
        let plain = "claude · 1 messages";
        assert_eq!(imported.details("plain"), (plain, plain));
        assert_eq!(root_texts(tx, "Title plain"), [NOTICE]);
        let (previewed, committed) = imported.details("tree");
        assert_eq!(previewed, "1 messages · 1 agent · claude");
        assert_eq!(committed, "0 messages · 1 agent · claude");
        assert_eq!(root_texts(tx, "Title tree")[0], NOTICE);
    });
}

#[test]
fn more_messages_than_are_counted_are_never_shown_as_an_exact_number() {
    let source = Umcode::new("many");
    source.root("r");
    source.agent("r", "r", "a", "completed");
    source
        .main
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10001)
               INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
               SELECT 'm' || i, 'r', 'user', 0, printf('%06d', i), '1', '{\"text\":\"q\"}' FROM n;",
        )
        .unwrap();
    with_tx(|tx| {
        let imported = source.import(tx, &[]);
        let (previewed, committed) = imported.details("r");
        assert_eq!(previewed, "more than 10000 messages · 1 agent · claude");
        assert_eq!(committed, "500 messages · 1 agent · claude");
        let texts = root_texts(tx, "Title r");
        assert_eq!(texts.len(), 502);
        assert_eq!(texts[500], "More than 9500 earlier messages not imported.");
        assert!(!texts[501].contains("earlier"), "{}", texts[501]);
    });
}
