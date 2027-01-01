// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use akort_proto::v1::{self, AgentState};

use super::logged;
use super::support::*;
use crate::import::t3::tests::{add_threads, lineage};
use crate::storage::Tx;

/// A root with nested agents, a plan, findings, todos and PRs, its fork, and a side chat.
pub(super) fn full(name: &str) -> Umcode {
    let source = Umcode::new(name);
    source.root("r");
    source.message("r", "m1", "user", "build it");
    source.message("r", "m2", "assistant", "on it");
    source.agent("r", "r", "a", "running");
    source.message("a", "m3", "user", "part a");
    source.agent("r", "a", "b", "waiting");
    source.sub("leaf", "r", None, "running");
    let side = lineage("r", Some("a"), "fork", ",\"sideChat\":true");
    let fork = lineage("r", Some("r"), "fork", "");
    add_threads(&source.main, &[("side", "2", &side), ("f", "3", &fork)]);
    source.agent("r", "f", "c", "pending");
    source.pr("r", 1, "open");
    source.pr("b", 2, "merged");
    source.proposed_plan("r", "The proposal");

    let nodes = [
        ("n1", "done", Some("a")),
        ("n2", "done", Some("b")),
        ("n3", "pending", None),
    ];
    source.plan("r", &nodes);
    source.finding("r", 1, Some("n3"));
    source.finding("r", 2, None);
    source.todo("r", "open", false);
    source.todo("b", "shut", true);
    source
        .fork
        .execute_batch(
            "INSERT INTO fork_orch_plan_edges VALUES ('plan_r', 'n3', 'n1');
             INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind,
               role_slug, role_source, source, created_at)
             VALUES ('a', 'r', 'r', 1, 'subagent', 'tester', 'orch_delegate', 'delegate', '1'),
               ('b', 'r', 'a', 2, 'subagent', 'lead', 'orch_delegate', 'delegate', '1'),
               ('c', 'f', 'f', 1, 'subagent', 'speccer', 'orch_delegate', 'delegate', '1');",
        )
        .unwrap();
    source
}

const ROOT_DETAIL: &str = "2 messages · 3 agents · plan 3 nodes · proposed plan · 2 todos · 2 PRs · 1 side chat not imported · claude";

#[test]
fn every_kind_of_entity_goes_from_preview_to_commit() {
    let source = full("full");
    let ((), log) = logged(|| with_tx(|tx| check_full(&source, tx)));
    assert!(!log.contains("umcode_"), "{log}");
}

fn check_full(source: &Umcode, tx: &mut Tx) {
    let imported = source.import(tx, &[]);
    assert_eq!(
        titles(&imported.previewed, "thread"),
        ["Title r", "Title f"]
    );
    assert!(titles(&imported.previewed, "notice").is_empty());
    assert_eq!(imported.details("r"), (ROOT_DETAIL, ROOT_DETAIL));
    let fork = "0 messages · 1 agent · claude";
    assert_eq!(imported.details("f"), (fork, fork));

    let agents = tx.rows::<v1::Agent>();
    let by_id: BTreeMap<&str, &v1::Agent> = agents
        .values()
        .map(|agent| (agent.r#ref.as_ref().unwrap().id.as_str(), agent))
        .collect();
    let mut children: Vec<(&str, &str, &str, AgentState)> = agents
        .values()
        .filter_map(|agent| {
            let parent = by_id[agent.parent_id.as_deref()?];
            let role = agent.role_key.as_str();
            Some((
                agent.title.as_str(),
                parent.title.as_str(),
                role,
                agent.state(),
            ))
        })
        .collect();
    children.sort_unstable_by_key(|child| child.0);
    assert_eq!(
        children,
        [
            (
                "Agent leaf · was running",
                "Coordinator",
                "researcher",
                AgentState::Done
            ),
            (
                "Agent s-a · was running",
                "Coordinator",
                "tester",
                AgentState::Done
            ),
            (
                "Agent s-b · was waiting",
                "Agent s-a · was running",
                "lead",
                AgentState::Done
            ),
            (
                "Agent s-c · was pending",
                "Coordinator",
                "speccer",
                AgentState::Done
            ),
        ]
    );
    let named = |title: &str| agents.values().find(|agent| agent.title == title).unwrap();
    let id = |title: &str| named(title).r#ref.as_ref().unwrap().id.as_str();
    let turns = transcript(tx, named("Agent s-a · was running"));
    assert_eq!(turns[0], "part a");
    assert!(turns[1].contains("Role: tester."), "{turns:?}");
    let turns = transcript(tx, named("Agent leaf · was running"));
    assert_eq!(turns[..2], ["Do leaf", "Did leaf"]);

    let roots: Vec<Vec<String>> = agents
        .values()
        .filter(|agent| agent.parent_id.is_none())
        .map(|agent| transcript(tx, agent))
        .collect();
    let of = |len: usize| roots.iter().find(|turns| turns.len() == len).unwrap();
    let root = of(5);
    assert_eq!(root[..3], ["build it", "on it", "The proposal"]);
    assert!(
        root[3].starts_with("Umcode plan record: Ship\n"),
        "{root:?}"
    );
    for part in [
        "Agents: 3.",
        "Plan \"Ship\": 3 nodes, 1 unfinished.",
        "Findings: 2, 2 open.",
    ] {
        assert!(root[4].contains(part), "{part}: {root:?}");
    }
    assert!(of(1)[0].contains("This thread is a fork"));

    let nodes = tx.rows::<v1::PlanNode>();
    let mut found: Vec<(&str, &str, bool)> = nodes
        .values()
        .map(|node| {
            let done = tx.internal_ref().nodes[&node.id].done;
            (node.title(), node.owner.as_str(), done)
        })
        .collect();
    found.sort_unstable();
    let root_id = agents
        .values()
        .find(|agent| agent.parent_id.is_none() && agent.child_count == 2)
        .map(|agent| agent.r#ref.as_ref().unwrap().id.as_str());
    assert_eq!(
        found,
        [
            ("#1 Fix · open", root_id.unwrap(), true),
            ("#2 Fix · merged", id("Agent s-b · was waiting"), true),
            ("Node n1", id("Agent s-a · was running"), true),
            ("Node n2", id("Agent s-b · was waiting"), true),
            ("Node n3", "", false),
            ("Plan-wide findings", "", true),
        ]
    );
    let title = |id: &str| nodes[id].title();
    let edges = tx.rows::<v1::Edge>().values();
    let edges = edges.map(|edge| (title(&edge.prerequisite_id), title(&edge.dependent_id)));
    assert_eq!(edges.collect::<Vec<_>>(), [("Node n1", "Node n3")]);
    let findings = tx.rows::<v1::Finding>().values();
    let mut findings: Vec<_> = findings
        .map(|finding| (finding.summary.as_str(), title(&finding.lane_id)))
        .collect();
    findings.sort_unstable();
    assert_eq!(
        findings,
        [("Leak 1", "Node n3"), ("Leak 2", "Plan-wide findings")]
    );
    let todos = tx.rows::<v1::Todo>().values();
    let mut todos: Vec<_> = todos
        .map(|todo| (todo.title.as_str(), todo.agent_id.as_str(), todo.state()))
        .collect();
    todos.sort_unstable_by_key(|todo| todo.0);
    assert_eq!(
        todos,
        [
            ("Todo open", root_id.unwrap(), v1::TodoState::Pending),
            (
                "Todo shut",
                id("Agent s-b · was waiting"),
                v1::TodoState::Done
            ),
        ]
    );
    let prs = tx.rows::<v1::PullRequest>();
    let prs: Vec<&str> = prs.keys().map(String::as_str).collect();
    assert_eq!(prs, ["pr-acme/app-1", "pr-acme/app-2"]);
}

#[test]
fn a_fork_can_be_imported_alone_with_the_previewed_counts() {
    let source = full("fork-only");
    with_tx(|tx| {
        let imported = source.import(tx, &["f"]);
        let (previewed, committed) = imported.details("f");
        assert_eq!(previewed, committed);
        assert_eq!(tx.rows::<v1::Mission>().len(), 1);
        assert_eq!(tx.rows::<v1::Agent>().len(), 2);
        assert!(tx.rows::<v1::PlanNode>().is_empty());
    });
}

/// The reader refuses and reports any plan with a scan, so a silent run proves every statement is indexed.
#[test]
fn the_real_load_path_runs_only_indexed_statements() {
    let source = full("indexed");
    let (tree, log) = logged(|| {
        source.scan().unwrap();
        source.load("r").tree.unwrap()
    });
    assert_eq!((tree.agents.len(), tree.root_system.len()), (3, 2));
    assert!(!log.contains("umcode_"), "{log}");

    source
        .fork
        .execute_batch("DROP INDEX fork_orch_plans_active;")
        .unwrap();
    let (scanned, log) = logged(|| source.scan().unwrap());
    let refused = "reason=\"umcode_query_refused\" query=\"plan\"";
    assert!(log.contains(refused), "{log}");
    let plan = scanned.migration.unwrap();
    assert_eq!(
        plan.markers[0].title,
        "Umcode plan, todos and roles could not be read"
    );
    let detail = &plan.threads[0].detail;
    assert!(detail.contains(" · plan not read"), "{detail}");
}
