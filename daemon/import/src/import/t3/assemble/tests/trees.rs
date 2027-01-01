// SPDX-License-Identifier: AGPL-3.0-only
//! Every child that is hidden from the list is in the tree of one mission, whatever says who its parent is.

use std::collections::BTreeMap;

use akort_proto::v1::{self, AgentState};

use super::logged;
use super::support::*;
use crate::import::t3::tests::{add_threads, lineage};

const TASK: &str = "thread:delegated-task:c";

fn listed(source: &Umcode) -> Vec<String> {
    let threads = source.scan().unwrap().migration.unwrap().threads;
    let mut ids: Vec<String> = threads.into_iter().map(|t| t.thread_id).collect();
    ids.sort_unstable();
    ids
}

fn v2(source: &Umcode, id: &str, payload: &str) {
    add_threads(&source.main, &[(id, "4", payload)]);
}

/// Title, title of the parent and state of each child agent, by title.
fn children(tx: &crate::storage::Tx) -> Vec<(String, String, AgentState)> {
    let agents = tx.rows::<v1::Agent>();
    let titles: BTreeMap<&str, &str> = agents
        .values()
        .map(|agent| (agent.r#ref.as_ref().unwrap().id.as_str(), &*agent.title))
        .collect();
    let mut children: Vec<_> = agents
        .values()
        .filter_map(|agent| {
            let parent = titles[agent.parent_id.as_deref()?];
            Some((agent.title.clone(), parent.to_owned(), agent.state()))
        })
        .collect();
    children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    children
}

#[test]
fn a_child_known_by_any_single_evidence_is_one_agent_and_no_thread() {
    type Add = fn(&Umcode);
    let kinds: [(&str, Add, bool); 8] = [
        (
            "lineage",
            |s| v2(s, TASK, &lineage("r", Some("r"), "subagent", "")),
            false,
        ),
        (
            "lineage parent",
            |s| v2(s, TASK, r#"{"lineage":{"parentThreadId":"r"}}"#),
            false,
        ),
        (
            "lineage root",
            |s| v2(s, TASK, r#"{"lineage":{"rootThreadId":"r"}}"#),
            false,
        ),
        (
            "member",
            |s| {
                v2(s, TASK, "{}");
                s.member("r", "r", TASK);
            },
            false,
        ),
        (
            "subagent row",
            |s| {
                v2(s, TASK, "{}");
                s.sub("s", "r", Some(TASK), "running");
            },
            true,
        ),
        (
            "v1 member",
            |s| {
                s.v1_thread(TASK);
                s.member("r", "r", TASK);
            },
            false,
        ),
        ("messages and member", |s| s.member("r", "r", TASK), false),
        (
            "all of them",
            |s| {
                v2(s, TASK, &lineage("r", Some("r"), "subagent", ""));
                s.v1_thread(TASK);
                s.member("r", "r", TASK);
                s.sub("s", "r", Some(TASK), "running");
            },
            true,
        ),
    ];
    for (kind, add, live) in kinds {
        for v1_root in [false, true] {
            let source = Umcode::new("evidence");
            if v1_root {
                source.v1_thread("r");
            } else {
                source.root("r");
            }
            source.v1_message("r", "m1", "start");
            source.v1_message(TASK, "m2", "the task");
            add(&source);
            assert_eq!(listed(&source), ["r"], "{kind}, v1 root {v1_root}");
            let loaded = source.load("r");
            if !live {
                assert!(tree(&loaded).is_empty(), "{kind}");
                with_tx(|tx| {
                    source.import(tx, &[]);
                    assert_eq!(tx.rows::<v1::Mission>().len(), 1, "{kind}");
                    assert_eq!(tx.rows::<v1::Agent>().len(), 1, "{kind}");
                });
                continue;
            }
            assert_eq!(tree(&loaded), [format!("{TASK}<-")], "{kind}");
            let loaded = loaded.tree.unwrap();
            let agent = &loaded.agents[0];
            assert!(!agent.failed, "{kind}");
            let texts: Vec<&str> = agent.turns.iter().map(|turn| &*turn.text).collect();
            assert!(texts.contains(&"the task"), "{kind}: {texts:?}");
            with_tx(|tx| {
                source.import(tx, &[]);
                assert_eq!(tx.rows::<v1::Mission>().len(), 1, "{kind}");
                assert_eq!(tx.rows::<v1::Agent>().len(), 2, "{kind}");
            });
        }
    }
}

#[test]
fn a_mixed_tree_of_three_levels_keeps_parents_transcripts_plan_and_todos() {
    for v1_root in [false, true] {
        let source = Umcode::new("mixed");
        if v1_root {
            source.v1_thread("r");
            source.v1_message("r", "m1", "start");
            v2(&source, "a", "{}");
            source.sub("s-a", "r", Some("a"), "running");
        } else {
            source.root("r");
            source.message("r", "m1", "user", "start");
            source.agent("r", "r", "a", "running");
        }
        source.message("a", "m2", "user", "level one");
        source.v1_thread("b");
        source.v1_message("b", "m3", "level two");
        source.member("r", "a", "b");
        source.sub("s-b", "a", Some("b"), "waiting");
        source.v1_message("c", "m4", "level three");
        source.member("r", "b", "c");
        source.sub("s-c", "b", Some("c"), "pending");
        source.sub("leaf", "b", None, "running");
        source
            .main
            .execute_batch(
                "INSERT INTO projection_thread_sessions (thread_id, status, provider_name, provider_session_id, updated_at)
                 VALUES ('b', 'idle', 'codex', 'native-b', '1');",
            )
            .unwrap();
        source.plan("r", &[("n1", "done", Some("b"))]);
        source.proposed_plan("r", "The proposal");
        source.todo("r", "root", false);
        source.todo("c", "deep", true);

        assert_eq!(listed(&source), ["r"]);
        let loaded = source.load("r");
        assert_eq!(tree(&loaded), ["a<-", "b<a", "c<b", "subagent:leaf<b"]);
        let loaded = loaded.tree.unwrap();
        let b = loaded
            .agents
            .iter()
            .find(|agent| agent.source_id == "b")
            .unwrap();
        assert_eq!(b.provider.as_deref(), Some("codex"));
        assert_eq!(b.model.as_deref(), Some("gpt"));
        assert_eq!(b.native_session_id.as_deref(), Some("native-b"));

        with_tx(|tx| {
            let imported = source.import(tx, &[]);
            let (previewed, committed) = imported.details("r");
            assert_eq!(previewed, committed);
            let counts = "1 message · 4 agents · plan 1 node · proposed plan · 2 todos";
            assert!(previewed.starts_with(counts), "{previewed}");
            let row = |title: &str, parent: &str, state: AgentState| {
                (title.to_owned(), parent.to_owned(), state)
            };
            assert_eq!(
                children(tx),
                [
                    row(
                        "Agent leaf · was running",
                        "Agent s-b · was waiting",
                        AgentState::Done
                    ),
                    row("Agent s-a · was running", "Coordinator", AgentState::Done),
                    row(
                        "Agent s-b · was waiting",
                        "Agent s-a · was running",
                        AgentState::Done
                    ),
                    row(
                        "Agent s-c · was pending",
                        "Agent s-b · was waiting",
                        AgentState::Done
                    ),
                ]
            );
            let agents = tx.rows::<v1::Agent>();
            for (title, text) in [
                ("Agent s-a · was running", "level one"),
                ("Agent s-b · was waiting", "level two"),
                ("Agent s-c · was pending", "level three"),
            ] {
                let agent = agents.values().find(|agent| agent.title == title);
                assert_eq!(transcript(tx, agent.unwrap())[0], text);
            }
        });
    }
}

#[test]
fn a_source_with_only_messages_nests_its_delegated_tasks() {
    let source = Umcode::new("messages-only");
    source.message("r", "m1", "user", "start");
    source.message(TASK, "m2", "user", "the task");
    source.member("r", "r", TASK);
    source.sub("s-task", "r", Some(TASK), "running");
    source
        .main
        .execute_batch(
            "DROP TABLE orchestration_v2_projection_threads; DROP TABLE projection_threads;",
        )
        .unwrap();
    assert_eq!(listed(&source), ["r"]);
    assert_eq!(tree(&source.load("r")), [format!("{TASK}<-")]);
}

#[test]
fn conflicting_evidence_puts_a_child_in_one_mission_only() {
    let source = Umcode::new("conflict");
    for id in ["r1", "r2"] {
        source.root(id);
        source.message(id, &format!("m-{id}"), "user", "start");
    }
    v2(&source, "c", &lineage("r1", Some("r1"), "subagent", ""));
    source.sub("s-c", "r1", Some("c"), "running");
    source.member("r2", "r2", "c");
    source.sub("s", "r2", Some("c"), "running");
    assert_eq!(tree(&source.load("r1")), ["c<-"]);
    let (loaded, log) = logged(|| source.load("r2"));
    assert_eq!(loaded.tree, None);
    let told = "reason=\"umcode_child_placed_elsewhere\" count=1";
    assert!(log.contains(told), "{log}");
    with_tx(|tx| {
        source.import(tx, &[]);
        assert_eq!(tx.rows::<v1::Mission>().len(), 2);
        assert_eq!(children(tx).len(), 1);
    });
}

#[test]
fn children_of_a_deleted_agent_move_up_in_v1_and_v2() {
    let source = Umcode::new("deleted");
    source.root("r");
    source.agent("r", "r", "a", "running");
    source.agent("r", "a", "b", "running");
    source.v1_thread("old");
    source.member("r", "b", "old");
    source.sub("s-old", "b", Some("old"), "running");
    v2(&source, "last", "{}");
    source.member("r", "old", "last");
    source.sub("s-last", "old", Some("last"), "running");
    source
        .main
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET deleted_at = '9' WHERE thread_id = 'a';
             UPDATE projection_threads SET deleted_at = '9' WHERE thread_id = 'old';",
        )
        .unwrap();
    assert_eq!(tree(&source.load("r")), ["b<-", "last<b"]);
}

#[test]
fn agents_below_side_chats_are_imported_and_the_side_chats_stay_counted() {
    let source = Umcode::new("side");
    source.root("r");
    source.agent("r", "r", "a", "running");
    let side = |parent: &str| lineage("r", Some(parent), "fork", ",\"sideChat\":true");
    v2(&source, "side", &side("a"));
    v2(&source, "side2", &side("side"));
    source.agent("r", "side", "x", "running");
    source.agent("r", "side2", "y", "running");
    source.sub("leaf", "side", None, "running");
    let (loaded, log) = logged(|| source.load("r"));
    assert_eq!(tree(&loaded), ["a<-", "subagent:leaf<a", "x<a", "y<a"]);
    assert_eq!(loaded.tree.unwrap().outline.side_chats, 2);
    let told = "reason=\"umcode_side_chat_agents_moved\" count=3";
    assert!(log.contains(told), "{log}");
}

#[test]
fn settled_subagents_are_skipped_logged_and_never_promoted_to_top_level() {
    let source = Umcode::new("settled-skip");
    source.root("r");
    source.message("r", "m1", "user", "hi");
    source.agent("r", "r", "done", "completed");
    source.message("done", "m2", "user", "finished work");
    source.agent("r", "done", "active", "running");
    source.message("active", "m3", "user", "still going");
    let ((ids, loaded), log) = logged(|| (listed(&source), source.load("r")));
    assert_eq!(ids, ["r"]);
    assert_eq!(tree(&loaded), ["active<-"]);
    assert!(
        log.contains("reason=\"umcode_settled_agents_skipped\" count=1"),
        "{log}"
    );
}

#[test]
fn agents_of_a_root_that_is_not_imported_are_counted_with_a_reason() {
    let source = Umcode::new("unplaced");
    for n in 0..251 {
        let id = format!("t{n:03}");
        source.root(&id);
        source.message(&id, &format!("m{n}"), "user", "hi");
    }
    source.agent("t250", "t250", "over", "completed");
    source.root("shut");
    source.agent("shut", "shut", "inside", "completed");
    source
        .main
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET archived_at = '9' WHERE thread_id = 'shut';",
        )
        .unwrap();
    let (ids, log) = logged(|| listed(&source));
    assert_eq!(ids.len(), 250);
    assert!(!ids.iter().any(|id| id == "over" || id == "inside"));
    for reason in [
        "umcode_child_root_over_limit",
        "umcode_child_root_archived_or_deleted",
    ] {
        let told = format!("reason=\"{reason}\" count=1");
        assert_eq!(log.matches(&told).count(), 1, "{told}: {log}");
    }
}

#[test]
fn settled_top_level_threads_are_skipped_in_preview_and_commit() {
    let source = Umcode::new("settled-top");
    source.root("live");
    source.message("live", "m-live", "user", "still active");
    source.root("by-override");
    source.message("by-override", "m-ovr", "user", "done override");
    source.agent("by-override", "by-override", "sub-under-settled", "running");
    source.root("by-at");
    source.message("by-at", "m-at", "user", "done at");
    source
        .main
        .execute_batch(
            r#"UPDATE orchestration_v2_projection_threads
                 SET payload_json = '{"lineage":{"rootThreadId":"by-override"},"settledOverride":"settled"}'
                 WHERE thread_id = 'by-override';
               UPDATE orchestration_v2_projection_threads
                 SET payload_json = '{"lineage":{"rootThreadId":"by-at"},"settledAt":"2026-06-01T00:00:00Z"}'
                 WHERE thread_id = 'by-at';"#,
        )
        .unwrap();
    let ((ids, live_loaded, settled_loaded), log) = logged(|| {
        (
            listed(&source),
            source.load("live"),
            source.load("by-override"),
        )
    });
    assert_eq!(ids, ["live"]);
    assert_eq!(live_loaded.turns.len(), 1);
    assert!(settled_loaded.turns.is_empty());
    assert!(
        log.contains("reason=\"umcode_settled_threads_skipped\" count=2"),
        "{log}"
    );
    assert!(!log.contains("umcode_child_root_over_limit"), "{log}");
}
