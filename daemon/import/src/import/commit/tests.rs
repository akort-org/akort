// SPDX-License-Identifier: AGPL-3.0-only
//! Commit tests on hand-built trees.

mod batches;
mod end_to_end;
mod parity;
mod support;

use std::collections::BTreeSet;

use super::tree::{
    MAX_STATE_ENTITIES, initial_agent_meta, initial_mission_meta, initial_node_meta,
};
use super::*;
use crate::import::UNSCRUBBED_MIGRATION_REDACTED;
use crate::import::snapshots::{LoadedThreadTurns, MigrationTurn};
use crate::import::umcode::{AgentSlot, LoadedTree, TreeOutline};
use support::*;

const NOTHING: &str = "Imported from Umcode; nothing was resumed.";

#[test]
fn a_tree_is_written_once_in_scope_order() {
    with_tx(|tx| {
        let threads = vec![("t", Some(loaded(&["hi"], 120, Some(full_tree()))))];
        let record = commit(tx, SourceKind::T3Code, threads).expect("commit");
        let events = events(tx);

        let mut kinds: Vec<&str> = events.iter().map(|event| event.0.as_str()).collect();
        kinds.dedup();
        assert_eq!(
            kinds,
            [
                "projects",
                "missions",
                "agents",
                "transcript",
                "todos",
                "plan_nodes",
                "edges",
                "findings",
                "prs"
            ]
        );
        for (kind, id, project) in &events {
            assert!(kind == "todos" || project.is_some(), "{kind} {id}");
        }
        let written: BTreeSet<_> = events
            .iter()
            .map(|e| (e.0.as_str(), e.1.as_str()))
            .collect();
        assert_eq!(written.len(), events.len(), "a row was written twice");
        let created: BTreeSet<_> = record
            .created
            .iter()
            .map(|r| (r.kind.as_str(), r.id.as_str()))
            .collect();
        assert_eq!(created, written);
        assert_eq!(record.created.len(), events.len());
        assert!(record.created.iter().all(|r| r.revision == 1));

        let root = agent_named(tx, "Coordinator");
        let (lead, worker) = (agent_named(tx, "lead"), agent_named(tx, "worker"));
        let scout = agent_named(tx, "scout");
        assert_eq!(root.state(), v1::AgentState::Waiting);
        assert_eq!(worker.state(), v1::AgentState::Failed);
        assert_eq!(scout.state(), v1::AgentState::Done);
        assert_eq!(lead.parent_id.as_deref(), Some(id_of(&root)));
        assert_eq!(worker.parent_id.as_deref(), Some(id_of(&lead)));
        let child_counts = [&root, &lead, &worker, &scout].map(|a| a.child_count);
        assert_eq!(child_counts, [1, 2, 0, 0]);
        let mission = tx.rows::<v1::Mission>().values().next().expect("mission");
        let counts = v1::AgentCounts {
            waiting: 1,
            done: 2,
            failed: 1,
            ..Default::default()
        };
        assert_eq!(mission.counts, Some(counts));

        let system = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;
        let turns = transcript_with_labels(tx, &root);
        assert_eq!(turns.len(), 3);
        assert_eq!(
            turns[1],
            (system, Some("Umcode import".into()), "plan text".into())
        );
        let note = format!(
            "{NOTHING} Agents: 5 (3 imported). Plan \"Ship\": 2 nodes, 1 unfinished. \
             Findings: 1, 1 open. Todos: 3. PRs: 2. 1 side chat not imported. \
             120 earlier messages not imported. Ask the owner before running this plan."
        );
        assert_eq!(turns[2], (system, Some("Umcode import".into()), note));
        assert_eq!(
            transcript_with_labels(tx, &worker)[1],
            (system, Some("Umcode import".into()), "note".into())
        );

        let mission_id = mission.r#ref.as_ref().expect("ref").id.clone();
        let internal = tx.internal_ref();
        assert_eq!(internal.missions[&mission_id], initial_mission_meta("env"));
        for (agent, turns, ordinal) in [(&root, 3, 0), (&lead, 2, 1), (&worker, 2, 2)] {
            let expected = initial_agent_meta(&mission_id, id_of(agent), turns, ordinal);
            assert_eq!(internal.agents[id_of(agent)], expected);
            assert_eq!(origin(tx, agent)["imported_through_ordinal"], turns);
        }
        assert_eq!(origin(tx, &worker)["source_thread_id"], "src-worker");
        assert_eq!(origin(tx, &worker)["source_flavor"], "t3_code");

        let nodes = tx.rows::<v1::PlanNode>();
        assert_eq!(nodes.len(), 4);
        for (id, node) in nodes {
            let meta = internal.nodes.get(id).expect("node meta");
            assert_eq!(*meta, initial_node_meta(&mission_id, meta.done));
            assert_eq!((node.verdict, &node.reviewed_sha), (None, &None));
            assert_eq!(node.requires_pr, meta.done.then_some(false));
            assert_eq!(node.owner.is_empty(), !meta.done);
        }
        let prs: Vec<_> = tx.rows::<v1::PullRequest>().values().collect();
        assert_eq!(prs.len(), 2);
        assert_ne!(prs[0].lane_id, prs[1].lane_id);
        for pr in prs {
            assert!(!pr.watched);
            let lane = &nodes[&pr.lane_id];
            assert!(lane.title().starts_with(&format!("#{} ", pr.number)));
            assert_eq!(
                pr.queue_state() == v1::MergeQueueState::Merged,
                pr.number == 12
            );
        }
        let edge = tx.rows::<v1::Edge>().values().next().expect("edge");
        assert_eq!(nodes[&edge.prerequisite_id].title(), "a");
        let finding = tx.rows::<v1::Finding>().values().next().expect("finding");
        assert_eq!(
            (&finding.lane_id, nodes[&finding.lane_id].title()),
            (&edge.dependent_id, "b")
        );
        let mut todos: Vec<_> = tx.rows::<v1::Todo>().values().collect();
        todos.sort_by_key(|todo| &todo.title);
        let todos: Vec<_> = todos
            .iter()
            .map(|t| (t.agent_id.as_str(), t.ordinal))
            .collect();
        assert_eq!(
            todos,
            [(id_of(&lead), 1), (id_of(&root), 1), (id_of(&root), 2)]
        );

        assert!(tx.rows::<v1::Pin>().is_empty() && tx.rows::<v1::FileLock>().is_empty());
        assert!(internal.node_specs.is_empty() && internal.lane_pr_order.is_empty());
        assert_eq!((count(tx, "outbox"), count(tx, "session_handles")), (0, 0));
        let item = &record.items[1];
        assert_eq!(item.message_count, Some(1));
        assert_eq!(
            item.detail(),
            "1 message · 5 agents (3 imported) · plan 2 nodes · 3 todos · 2 PRs · \
             1 side chat not imported · claude · opus"
        );
    });
}

#[test]
fn a_bad_tree_or_one_entity_over_the_budget_is_refused_before_any_write() {
    let nodes = |count: usize| LoadedTree {
        plan_nodes: vec![node("n", false, None); count],
        ..Default::default()
    };
    let half = MAX_STATE_ENTITIES / 2;
    let unfinished_owner = LoadedTree {
        plan_nodes: vec![node("n", false, Some(AgentSlot::Root))],
        ..Default::default()
    };
    for (second, accepted) in [
        (nodes(half), true),
        (nodes(half + 1), false),
        (unfinished_owner, false),
    ] {
        with_tx(|tx| {
            let threads = vec![
                ("a", Some(loaded(&["hi"], 0, Some(nodes(half))))),
                ("b", Some(loaded(&["hi"], 0, Some(second)))),
            ];
            let result = commit(tx, SourceKind::T3Code, threads);
            assert_eq!(result.is_ok(), accepted);
            assert_eq!(events(tx).is_empty(), !accepted);
            assert_eq!(tx.internal_ref().sequence == 0, !accepted);
            assert_eq!(
                tx.internal_ref().missions.len(),
                if accepted { 2 } else { 0 }
            );
        });
    }
}

#[test]
fn without_a_tree_the_rows_are_those_of_a_plain_thread() {
    for kind in [
        SourceKind::T3Code,
        SourceKind::ClaudeCode,
        SourceKind::Codex,
    ] {
        with_tx(|tx| {
            let threads = vec![("t", Some(loaded(&["one", "two"], 7, None)))];
            let record = commit(tx, kind, threads).expect("commit");
            let created: Vec<&str> = record.created.iter().map(|r| r.kind.as_str()).collect();
            let expected = ["projects", "transcript", "transcript", "agents", "missions"];
            assert_eq!(created, expected);
            assert_eq!(events(tx).len(), 5);
            let root = agent_named(tx, "Coordinator");
            let owner = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
            assert_eq!(
                transcript(tx, &root),
                [(owner, "one".into()), (owner, "two".into())]
            );
            assert_eq!(root.child_count, 0);
            assert_eq!(tx.internal_ref().agent_ordinal, 0);
            assert_eq!(origin(tx, &root)["source_flavor"], kind.as_str());
            assert_eq!(origin(tx, &root)["imported_through_ordinal"], 2);
            let item = &record.items[1];
            assert_eq!(
                (item.detail(), item.message_count),
                ("from preview", Some(9))
            );
        });
    }
}

#[test]
fn an_empty_root_needs_a_tree_and_is_reported() {
    let fork = LoadedTree {
        outline: TreeOutline {
            fork: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let children = LoadedTree {
        agents: vec![agent("lead", AgentSlot::Root, false)],
        ..Default::default()
    };
    let threads = vec![
        ("fork", Some(loaded(&[], 0, Some(fork)))),
        ("children", Some(loaded(&[], 0, Some(children)))),
        ("empty", Some(LoadedThreadTurns::default())),
    ];
    let (record, seen) = warnings(|| {
        with_tx(|tx| {
            let record = commit(tx, SourceKind::T3Code, threads).expect("commit");
            for agent in tx
                .rows::<v1::Agent>()
                .values()
                .filter(|a| a.parent_id.is_none())
            {
                let turns = transcript(tx, agent);
                assert!(
                    turns.len() == 1 && turns[0].1.starts_with(NOTHING),
                    "{turns:?}"
                );
            }
            record
        })
    });
    let copied: Vec<bool> = record.items.iter().map(|i| i.copy_ref.is_some()).collect();
    assert_eq!(copied, [true, true, true, false]);
    assert_eq!(
        record.items[3].disposition(),
        v1::ImportItemDisposition::Skipped
    );
    assert_eq!(
        record.items[3].detail(),
        "Has no message that can be imported, so not imported"
    );
    assert_eq!(seen, ["reason=\"import_thread_empty\" count=1 "]);
}

#[test]
fn a_thread_that_is_gone_at_its_load_refuses_the_whole_commit() {
    for kind in [
        SourceKind::T3Code,
        SourceKind::ClaudeCode,
        SourceKind::Codex,
    ] {
        with_tx(|tx| {
            let threads = vec![("kept", Some(loaded(&["hi"], 0, None))), ("missing", None)];
            let refused = commit(tx, kind, threads).expect_err("a refusal");
            assert_eq!(refused.code(), Some(v1::IssueCode::RevisionConflict));
            let reason = &refused
                .issue()
                .provider
                .as_ref()
                .expect("reason")
                .reason_code;
            assert_eq!(reason, crate::import::ITEM_DRIFTED);
            assert!(tx.rows::<v1::Project>().is_empty() && tx.rows::<v1::Mission>().is_empty());
            assert!(tx.rows::<v1::Agent>().is_empty());
        });
    }
}

#[test]
fn a_stored_pull_request_is_never_written_again() {
    with_tx(|tx| {
        let live = v1::PullRequest {
            r#ref: Some(tx.make_ref("prs", "pr-Acme/App-12", 4)),
            repo_id: "Acme/App".into(),
            number: 12,
            lane_id: "live-lane".into(),
            watched: true,
            ..Default::default()
        };
        tx.put(live.clone());
        let second = LoadedTree {
            prs: vec![
                pr("ACME/app", 13, AgentSlot::Root),
                pr("sk-abcdefghijklmnop123456/app", 1, AgentSlot::Root),
            ],
            outline: TreeOutline {
                prs: tally(2, 2),
                ..Default::default()
            },
            ..Default::default()
        };
        let threads = vec![
            ("a", Some(loaded(&["hi"], 0, Some(full_tree())))),
            ("b", Some(loaded(&["hi"], 0, Some(second)))),
        ];
        let record = commit(tx, SourceKind::T3Code, threads).expect("commit");
        let prs = tx.rows::<v1::PullRequest>();
        assert_eq!(
            prs.keys().collect::<Vec<_>>(),
            ["pr-Acme/App-12", "pr-acme/app-13"]
        );
        assert_eq!(prs["pr-Acme/App-12"], live);
        assert_eq!(
            tx.rows::<v1::PlanNode>().len(),
            3,
            "a skipped PR leaves no lane"
        );
        assert!(record.items[1].detail().contains("2 PRs (1 imported)"));
        let notes: Vec<String> = tx
            .rows::<v1::Agent>()
            .values()
            .filter(|agent| agent.parent_id.is_none())
            .map(|root| transcript(tx, root).pop().expect("note").1)
            .collect();
        assert!(notes[0].contains("PRs: 2 (1 imported, 1 already linked in Akort)."));
        assert!(notes[1].contains("PRs: 2 (0 imported, 1 already linked in Akort)."));
    });
}

#[test]
fn every_text_is_scrubbed_and_fails_closed() {
    const KEY: &str = "sk-abcdefghijklmnop123456";
    const OPEN_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIhunter2";
    let texts = [KEY, OPEN_PEM];
    for text in texts {
        with_tx(|tx| {
            let mut tree = full_tree();
            tree.agents[0].title = text.into();
            tree.agents[0].turns[0].text = text.into();
            tree.plan_title = Some(text.into());
            tree.plan_nodes[0].title = text.into();
            tree.findings[0].summary = text.into();
            tree.findings[0].reason = Some(text.into());
            tree.findings[0].revisit_when = Some(text.into());
            tree.todos[0].title = text.into();
            tree.todos[0].reason = Some(text.into());
            tree.todos[0].unblock_when = Some(text.into());
            tree.prs[0].lane_title = text.into();
            tree.prs[0].base = text.into();
            tree.prs[0].branch = text.into();
            tree.root_system[0].text = text.into();
            tree.root_system.push(MigrationTurn {
                fully_scrubbed: false,
                ..turn("system", "cut short")
            });
            let threads = vec![("t", Some(loaded(&["hi"], 0, Some(tree))))];
            commit(tx, SourceKind::T3Code, threads).expect("commit");
            let root = transcript(tx, &agent_named(tx, "Coordinator"));
            assert_eq!(root[2].1, UNSCRUBBED_MIGRATION_REDACTED);
            assert!(root[3].1.starts_with(NOTHING));
            let rows = format!("{:?} {root:?}", tx.state().tables);
            assert!(!rows.contains("abcdefghijkl") && !rows.contains("hunter2"));
            for agent in tx.rows::<v1::Agent>().values() {
                let turns = format!("{:?}", transcript(tx, agent));
                assert!(!turns.contains("abcdefghijkl") && !turns.contains("hunter2"));
            }
        });
    }
}

#[test]
fn claude_and_codex_trees_commit_under_their_real_source_and_labels() {
    let two_level = |provider: &str| {
        let mut lead = agent("Lead", AgentSlot::Root, false);
        lead.role_key = "lead";
        lead.provider = Some(provider.into());
        let mut worker = agent("Worker", AgentSlot::Child(0), false);
        worker.role_key = "implementer";
        worker.provider = Some(provider.into());
        let mut scout = agent("Scout", AgentSlot::Child(0), false);
        scout.role_key = "researcher";
        scout.provider = Some(provider.into());
        LoadedTree {
            outline: TreeOutline {
                agents: tally(3, 3),
                ..Default::default()
            },
            agents: vec![lead, worker, scout],
            ..Default::default()
        }
    };

    for (kind, provider, expected_label, expected_opening) in [
        (
            SourceKind::ClaudeCode,
            "claude",
            "Claude Code import",
            "Imported from Claude Code; nothing was resumed.",
        ),
        (
            SourceKind::Codex,
            "codex",
            "Codex import",
            "Imported from Codex; nothing was resumed.",
        ),
    ] {
        with_tx(|tx| {
            let tree = two_level(provider);
            let threads = vec![("t", Some(loaded(&["hi"], 0, Some(tree))))];
            commit(tx, kind, threads).expect("commit");

            let root = agent_named(tx, "Coordinator");
            let lead = agent_named(tx, "Lead");
            let worker = agent_named(tx, "Worker");
            let scout = agent_named(tx, "Scout");

            assert_eq!(lead.parent_id.as_deref(), Some(id_of(&root)));
            assert_eq!(worker.parent_id.as_deref(), Some(id_of(&lead)));
            assert_eq!(scout.parent_id.as_deref(), Some(id_of(&lead)));
            assert_eq!(
                [&root, &lead, &worker, &scout].map(|a| a.role_key.as_str()),
                ["coordinator", "lead", "implementer", "researcher"]
            );
            assert_eq!(
                [&root, &lead, &worker, &scout].map(|a| a.title.as_str()),
                ["Coordinator", "Lead", "Worker", "Scout"]
            );
            assert_eq!(
                [&root, &lead, &worker, &scout].map(|a| a.child_count),
                [1, 2, 0, 0]
            );
            for a in [&root, &lead, &worker, &scout] {
                assert_eq!(origin(tx, a)["source_flavor"], kind.as_str());
            }

            let system = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;
            let root_turns = transcript_with_labels(tx, &root);
            assert_eq!(root_turns.len(), 2);
            assert_eq!(root_turns[1].0, system);
            assert_eq!(root_turns[1].1.as_deref(), Some(expected_label));
            assert_eq!(root_turns[1].2, format!("{expected_opening} Agents: 3."));

            for child in [&lead, &worker, &scout] {
                let turns = transcript_with_labels(tx, child);
                assert_eq!(turns.len(), 2);
                assert_eq!(
                    turns[1],
                    (system, Some(expected_label.into()), "note".into())
                );
            }
        });
    }
}

#[test]
fn non_t3_redaction_warning_does_not_emit_umcode_reason() {
    let (_, seen) = warnings(|| {
        with_tx(|tx| {
            let mut tree = LoadedTree {
                outline: TreeOutline {
                    agents: tally(1, 1),
                    ..Default::default()
                },
                agents: vec![agent("Lead", AgentSlot::Root, false)],
                ..Default::default()
            };
            tree.agents[0].turns[0] = MigrationTurn {
                fully_scrubbed: false,
                ..turn("user", "cut short")
            };
            let threads = vec![("t", Some(loaded(&["hi"], 0, Some(tree))))];
            commit(tx, SourceKind::ClaudeCode, threads).expect("commit");
        });
    });
    assert_eq!(seen, ["reason=\"import_text_redacted\" count=1 "]);
}
