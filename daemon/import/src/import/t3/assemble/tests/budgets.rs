// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Instant;

use akort_proto::v1;

use super::logged;
use super::support::*;
use crate::import::commit::tree::MAX_STATE_ENTITIES;
use crate::import::umcode::{AgentSlot, Tally};

fn state_entities(tx: &crate::storage::Tx) -> usize {
    let agents = tx.rows::<v1::Agent>().values();
    let children = agents.filter(|agent| agent.parent_id.is_some()).count();
    children + tx.rows::<v1::PlanNode>().len()
}

#[test]
fn a_hundred_plans_with_a_plan_wide_finding_stay_within_the_state_budget() {
    let source = Umcode::new("plans");
    let ids: Vec<String> = (0..100).map(|n| format!("r{n:02}")).collect();
    for id in &ids {
        source.root(id);
        let nodes = ["n0", "n1", "n2", "n3", "n4", "n5", "n6", "n7"];
        source.plan(id, &nodes.map(|node| (node, "pending", None)));
        source.finding(id, 1, None);
    }
    with_tx(|tx| {
        let (imported, log) = logged(|| source.import(tx, &[]));
        assert_eq!(state_entities(tx), MAX_STATE_ENTITIES);
        assert_eq!(tx.rows::<v1::Finding>().len(), 100);
        for id in &ids {
            let (previewed, committed) = imported.details(id);
            assert_eq!(previewed, "0 messages · plan 8 nodes (7 imported) · claude");
            assert_eq!(previewed, committed);
        }
        let cut = "reason=\"umcode_plan_nodes_capped\" found=800 kept=700";
        assert_eq!(log.matches("umcode_plan_nodes_capped").count(), 3, "{log}");
        // Preview, stage and commit read the source once each.
        assert_eq!(log.matches(cut).count(), 3, "one per read: {log}");
    });
}

#[test]
fn a_partial_selection_writes_exactly_the_previewed_counts() {
    let source = Umcode::new("partial");
    let big = ["r0", "r1", "r2", "r3", "r4"];
    for root in big {
        source.root(root);
        for n in 0..210 {
            source.sub(&format!("{root}-{n}"), root, None, "completed");
        }
    }
    source.root("small");
    source.agent("small", "small", "only", "completed");
    let expected = |id: &str| match id {
        "small" => "0 messages · 1 agent · claude",
        // 799 places for five trees of 200.
        "r4" => "0 messages · 210 agents (159 imported) · claude",
        _ => "0 messages · 210 agents (160 imported) · claude",
    };
    for selected in [vec!["r4"], vec!["small", "r0"], Vec::new()] {
        with_tx(|tx| {
            let imported = source.import(tx, &selected);
            let all = ["small", "r0", "r1", "r2", "r3", "r4"];
            let picked = if selected.is_empty() {
                &all[..]
            } else {
                &selected
            };
            let mut agents = 0;
            for id in all {
                assert_eq!(imported.details(id).0, expected(id), "{id}");
            }
            for id in picked {
                assert_eq!(imported.details(id).1, expected(id), "{id}");
                agents += match *id {
                    "small" => 1,
                    "r4" => 159,
                    _ => 160,
                };
            }
            assert_eq!(state_entities(tx), agents);
            assert_eq!(tx.rows::<v1::Mission>().len(), picked.len());
        });
    }
}

#[test]
fn todos_and_prs_of_cut_agents_are_counted_and_only_prs_move_to_an_ancestor() {
    let source = Umcode::new("cut");
    source.root("r");
    source.agent("r", "r", "old", "completed");
    source.agent("r", "old", "older", "completed");
    source
        .main
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET updated_at = '1' WHERE thread_id IN ('old', 'older');",
        )
        .unwrap();
    for n in 0..199 {
        source.sub(&format!("new{n}"), "r", None, "running");
    }
    source.pr("older", 7, "open");
    source.todo("older", "lost", false);
    source.todo("old", "kept", true);
    source.todo("r", "mine", false);
    let (loaded, log) = logged(|| source.load("r"));
    let tree = loaded.tree.unwrap();
    tree.check().unwrap();
    assert_eq!(tree.agents.len(), 200);
    let old = tree.agents.iter().position(|a| a.source_id == "old");
    let old = AgentSlot::Child(old.unwrap());
    assert_eq!((tree.prs.len(), tree.prs[0].owner), (1, old));
    assert_eq!(tree.outline.todos, Tally { found: 3, kept: 2 });
    let todos = tree.todos.iter().map(|t| (t.title.as_str(), t.agent));
    assert_eq!(
        todos.collect::<Vec<_>>(),
        [("Todo mine", AgentSlot::Root), ("Todo kept", old)]
    );
    for cut in [
        "reason=\"umcode_agents_capped\" found=201 kept=200",
        "reason=\"umcode_todos_capped\" found=3 kept=2",
    ] {
        assert!(log.contains(cut), "{cut}: {log}");
    }
}

#[test]
fn twenty_thousand_threads_and_three_hundred_subagents_preview_in_time() {
    let source = Umcode::new("scale");
    source
        .main
        .execute_batch(
            r#"BEGIN;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
               INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
                 default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
               SELECT 't' || i, 'p', 'T' || i, 'claude', 'full', 'default', '1', printf('%05d', i),
                 json_object('lineage', json_object('rootThreadId', 't' || i), 'pad', printf('%.*c', 2000, 'x')) FROM n;
             INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
               SELECT 'm' || thread_id, thread_id, 'user', 0, '1', '1', '{"text":"hi"}'
               FROM orchestration_v2_projection_threads;
             UPDATE orchestration_v2_projection_threads SET updated_at = '99999' WHERE thread_id = 't1';
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
               INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
                 default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
               SELECT 'a' || i, 'p', 'A' || i, 'claude', 'full', 'default', '1', '1',
                 '{"lineage":{"rootThreadId":"t1","parentThreadId":"t1","relationshipToParent":"subagent"}}' FROM n;
             INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
                 provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
               SELECT 's' || thread_id, 't1', 'n', 'claude', thread_id, 'app', 'completed', '1', '1', '{}'
               FROM orchestration_v2_projection_threads WHERE title LIKE 'A%';
             COMMIT;"#,
        )
        .unwrap();
    // The best of three, so that other tests on a busy machine do not decide the result.
    let previews = (0..3).map(|_| {
        let started = Instant::now();
        source.scan().unwrap();
        started.elapsed()
    });
    let preview = previews.min().unwrap();
    let plan = source.scan().unwrap().migration.unwrap();
    let started = Instant::now();
    let tree = source.load("t1").tree.unwrap();
    println!("preview {preview:?}, load {:?}", started.elapsed());
    assert_eq!(plan.threads.len(), 250);
    assert_eq!(
        plan.threads[0].detail,
        "1 message · 300 agents (200 imported) · claude"
    );
    assert_eq!(tree.agents.len(), 200);
    assert!(preview.as_secs() < 5, "{preview:?}");
}
