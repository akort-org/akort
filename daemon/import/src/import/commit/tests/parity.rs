// SPDX-License-Identifier: AGPL-3.0-only
//! Parity invariants between imported agent trees and natively spawned Akort missions.

use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_authz::authz::CanonicalRole;
use akort_proto::v1;

use super::support::*;
use crate::import::source::SourceKind;
use crate::import::umcode::{AgentSlot, LoadedAgent, LoadedTree, TreeOutline};
use crate::storage::Tx;

fn child(
    name: &str,
    parent: AgentSlot,
    role_key: &'static str,
    provider: &str,
    failed: bool,
) -> LoadedAgent {
    LoadedAgent {
        role_key,
        provider: Some(provider.into()),
        turns: vec![
            turn("user", "task"),
            turn("assistant", "reply"),
            turn("system", "note"),
        ],
        ..agent(name, parent, failed)
    }
}

fn three_level_tree(provider: &str) -> LoadedTree {
    let lead = AgentSlot::Child(0);
    let worker = AgentSlot::Child(2);
    LoadedTree {
        outline: TreeOutline {
            agents: tally(5, 5),
            ..Default::default()
        },
        agents: vec![
            child("Lead", AgentSlot::Root, "lead", provider, false),
            child("Scout", AgentSlot::Root, "researcher", provider, false),
            child("Worker", lead, "implementer", provider, false),
            child("Reviewer", lead, "reviewer", provider, true),
            child("Tester", worker, "tester", provider, false),
        ],
        ..Default::default()
    }
}

fn counts_total(counts: &v1::AgentCounts) -> u64 {
    counts.running
        + counts.waiting
        + counts.needs_you
        + counts.queued
        + counts.done
        + counts.failed
        + counts.stopped
}

fn assert_native_parity(tx: &Tx) {
    let internal = tx.internal_ref();
    let guided = tx.make_ref("stages", "guided", 1);
    let mut daemon_child_ordinals = BTreeSet::new();
    let mut seen_threads = BTreeSet::new();

    for (mission_id, mission) in tx.rows::<v1::Mission>() {
        assert_eq!(mission.stage_ref.as_ref(), Some(&guided));
        assert_eq!(mission.pause_phase(), v1::PausePhase::Live);
        assert_eq!(mission.owner_epoch, 1);

        let mission_agents: BTreeMap<&str, &v1::Agent> = tx
            .rows::<v1::Agent>()
            .iter()
            .filter(|(id, _)| {
                internal
                    .agents
                    .get(id.as_str())
                    .is_some_and(|meta| meta.mission_id == *mission_id)
            })
            .map(|(id, agent)| (id.as_str(), agent))
            .collect();
        assert!(!mission_agents.is_empty(), "{mission_id} has no agents");

        let roots: Vec<(&str, &v1::Agent)> = mission_agents
            .iter()
            .filter(|(_, agent)| agent.parent_id.is_none())
            .map(|(&id, &agent)| (id, agent))
            .collect();
        assert_eq!(roots.len(), 1, "{mission_id} must have exactly one root");
        let (root_id, root) = roots[0];
        assert_eq!(root_id, mission.root_id);
        assert_eq!(root.state(), v1::AgentState::Waiting);
        assert_eq!(root.role_key, "coordinator");
        assert_eq!(root.title, "Coordinator");
        assert_eq!(internal.agents[root_id].ordinal, 0);

        let expected_counts = tx.state().agent_counts(mission_id);
        assert_eq!(mission.counts, Some(expected_counts));
        assert_eq!(counts_total(&expected_counts), mission_agents.len() as u64);

        let mut direct_children: BTreeMap<&str, u64> = BTreeMap::new();
        for (&id, &agent) in &mission_agents {
            let meta = &internal.agents[id];
            assert_eq!(agent.stage_ref.as_ref(), Some(&guided));
            assert_eq!(agent.execution_environment_id, tx.env);
            assert!(agent.pin_ref.is_none());
            assert!(agent.wave_id.is_none());
            assert!(
                CanonicalRole::parse(&agent.role_key).is_some(),
                "unknown role_key: {}",
                agent.role_key
            );

            if let Some(parent_id) = agent.parent_id.as_deref() {
                assert!(
                    mission_agents.contains_key(parent_id),
                    "parent {parent_id} is not in mission {mission_id}"
                );
                *direct_children.entry(parent_id).or_default() += 1;
                assert!(meta.ordinal > 0, "child ordinal must be non-zero");
                assert!(
                    daemon_child_ordinals.insert(meta.ordinal),
                    "duplicate daemon-wide child ordinal {}",
                    meta.ordinal
                );
                assert!(
                    internal.agents[parent_id].ordinal < meta.ordinal,
                    "parent ordinal must precede child ordinal"
                );
            }

            assert_eq!(agent.thread_id, format!("thread-{id}"));
            assert!(
                seen_threads.insert(agent.thread_id.clone()),
                "duplicate thread_id {}",
                agent.thread_id
            );
            let turns = transcript_with_labels(tx, agent);
            assert!(!turns.is_empty(), "agent {id} has no transcript turns");
            assert_eq!(meta.turn_id, format!("turn-{id}-{}", turns.len()));
            assert!(meta.turn_settled);
            assert_eq!(origin(tx, agent)["imported_through_ordinal"], turns.len());
        }

        for (&id, &agent) in &mission_agents {
            let actual = direct_children.get(id).copied().unwrap_or(0);
            assert_eq!(
                agent.child_count, actual,
                "child_count mismatch on agent {id}"
            );
        }
    }

    assert!(tx.rows::<v1::Pin>().is_empty());
    assert!(tx.rows::<v1::Wave>().is_empty());
    assert_eq!(count(tx, "outbox"), 0);
    assert_eq!(count(tx, "session_handles"), 0);
}

#[test]
fn three_level_trees_match_native_invariants_for_every_source() {
    for (kind, provider) in [
        (SourceKind::T3Code, "codex"),
        (SourceKind::ClaudeCode, "claude"),
        (SourceKind::Codex, "codex"),
    ] {
        with_tx(|tx| {
            let threads = vec![(
                "root",
                Some(loaded(&["hi"], 0, Some(three_level_tree(provider)))),
            )];
            commit(tx, kind, threads).expect("commit");
            assert_native_parity(tx);

            let mission = tx.rows::<v1::Mission>().values().next().expect("mission");
            assert_eq!(
                mission.counts,
                Some(v1::AgentCounts {
                    waiting: 1,
                    done: 4,
                    failed: 1,
                    ..Default::default()
                })
            );
            let root = agent_named(tx, "Coordinator");
            let lead = agent_named(tx, "Lead");
            let worker = agent_named(tx, "Worker");
            let tester = agent_named(tx, "Tester");
            assert_eq!(lead.parent_id.as_deref(), Some(id_of(&root)));
            assert_eq!(worker.parent_id.as_deref(), Some(id_of(&lead)));
            assert_eq!(tester.parent_id.as_deref(), Some(id_of(&worker)));
        });
    }
}

#[test]
fn child_ordinals_stay_unique_daemon_wide_across_missions_and_sources() {
    with_tx(|tx| {
        for (idx, (kind, provider)) in [
            (SourceKind::T3Code, "codex"),
            (SourceKind::ClaudeCode, "claude"),
            (SourceKind::Codex, "codex"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("root-{idx}");
            let threads = vec![(
                id.as_str(),
                Some(loaded(&["hi"], 0, Some(three_level_tree(provider)))),
            )];
            commit(tx, kind, threads).expect("commit");
        }
        assert_eq!(tx.rows::<v1::Mission>().len(), 3);
        assert_eq!(tx.rows::<v1::Agent>().len(), 18);
        assert_eq!(tx.internal_ref().agent_ordinal, 15);
        assert_native_parity(tx);
    });
}
