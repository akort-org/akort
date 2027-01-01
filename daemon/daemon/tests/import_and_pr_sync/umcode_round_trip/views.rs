// SPDX-License-Identifier: AGPL-3.0-only
//! The imported rows as the tree, plan, pull request and chat views read them.

use std::collections::{BTreeMap, BTreeSet};

use akort_client::StoreSnapshot;
use akort_proto::v1;

use super::host::{id, transcript};

pub const OWNER: i32 = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
pub const AGENT: i32 = v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32;
pub const SYSTEM: i32 = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;

pub fn mission<'a>(snapshot: &'a StoreSnapshot, title: &str) -> &'a v1::Mission {
    let mut found = snapshot.missions.values().filter(|m| m.title == title);
    found.next().unwrap_or_else(|| panic!("mission {title}"))
}

pub fn agent<'a>(snapshot: &'a StoreSnapshot, title: &str) -> &'a v1::Agent {
    let mut found = snapshot.agents.values().filter(|a| a.title == title);
    found.next().unwrap_or_else(|| panic!("agent {title}"))
}

pub fn node<'a>(snapshot: &'a StoreSnapshot, title: &str) -> &'a v1::PlanNode {
    let mut found = snapshot
        .plan_nodes
        .values()
        .filter(|n| n.title.as_deref() == Some(title));
    found.next().unwrap_or_else(|| panic!("plan node {title}"))
}

/// What the agent tree reads: parents, roles, states and counts.
pub fn assert_tree(s: &StoreSnapshot) {
    use v1::AgentState::{Done, Waiting};
    let main = mission(s, "Mission main");
    let counts = main.counts.expect("counts");
    assert_eq!((counts.waiting, counts.done, counts.failed), (1, 4, 0));
    let root = &s.agents[&main.root_id];
    assert_eq!(root.parent_id, None);
    let expected = [
        (
            "Lead the reader · was waiting",
            "Coordinator",
            "lead",
            Done,
            1,
        ),
        (
            "Search the docs · was waiting",
            "Coordinator",
            "researcher",
            Done,
            0,
        ),
        (
            "Build the reader · was pending",
            "Lead the reader · was waiting",
            "implementer",
            Done,
            1,
        ),
        (
            "Probe the schema · was running",
            "Build the reader · was pending",
            "reviewer",
            Done,
            0,
        ),
    ];
    assert_eq!(
        (
            root.title.as_str(),
            root.role_key.as_str(),
            root.child_count
        ),
        ("Coordinator", "coordinator", 2)
    );
    assert_eq!(root.state, Some(Waiting as i32));
    for (title, parent, role, state, children) in expected {
        let agent = agent(s, title);
        let above = agent.parent_id.as_deref().expect("parent");
        assert_eq!(s.agents[above].title, parent, "{title}");
        assert_eq!(agent.role_key, role, "{title}");
        assert_eq!(agent.state, Some(state as i32), "{title}");
        assert_eq!(agent.child_count, children, "{title}");
        assert_eq!(
            s.agent_mission(id(&agent.r#ref)).as_deref(),
            Some(id(&main.r#ref)),
            "{title}"
        );
    }
    assert!(
        !s.agents
            .values()
            .any(|agent| agent.title.starts_with("Settled helper")),
        "settled subagent must not be imported"
    );
    let fork = mission(s, "Fork of the importer");
    let child = agent(s, "Try the other way · was waiting");
    assert_eq!(child.parent_id.as_deref(), Some(fork.root_id.as_str()));
    assert_eq!(child.role_key, "mechanical");
    for agent in s.agents.values() {
        let children = s.agents.values();
        let children = children.filter(|a| a.parent_id.as_deref() == Some(id(&agent.r#ref)));
        assert_eq!(children.count() as u64, agent.child_count, "{agent:?}");
    }
}

/// What the plan view reads: kinds, owners, titles, edges and findings.
pub fn assert_plan(s: &StoreSnapshot) {
    use v1::PlanNodeKind::{Build, Decision, Lane, Review, Seam};
    let lead = id(&agent(s, "Lead the reader · was waiting").r#ref);
    for (title, kind, owner, requires_pr) in [
        ("Reader seam", Seam, lead, Some(false)),
        (
            "Decision: Which API? -> gRPC · done",
            Build,
            "",
            Some(false),
        ),
        ("Map rows", Lane, "", None),
        ("Pick a name", Decision, "", None),
        ("Commit rows · was running", Build, "", None),
        ("Review it", Review, "", None),
        ("Plan-wide findings", Review, "", Some(false)),
    ] {
        let node = node(s, title);
        assert_eq!(node.kind, Some(kind as i32), "{title}");
        assert_eq!(node.owner, owner, "{title}");
        assert_eq!(node.requires_pr, requires_pr, "{title}");
        assert_eq!(id(&node.gate_ref), node.id, "{title}");
    }
    for node in s.plan_nodes.values() {
        assert_eq!((node.verdict, &node.reviewed_sha), (None, &None));
        assert_eq!(node.exclusive_resource, None);
        assert!(node.owner.is_empty() || s.agents.contains_key(&node.owner));
    }

    let title = |id: &str| s.plan_nodes[id].title.clone().expect("title");
    let edges: BTreeSet<(String, String)> = s
        .plan_edges
        .values()
        .map(|edge| (title(&edge.prerequisite_id), title(&edge.dependent_id)))
        .collect();
    let expected = [
        ("Reader seam", "Map rows"),
        ("Decision: Which API? -> gRPC · done", "Map rows"),
        ("Map rows", "Commit rows · was running"),
        ("Pick a name", "Commit rows · was running"),
        ("Commit rows · was running", "Review it"),
    ];
    let expected = expected.map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(edges, BTreeSet::from(expected));
    assert_eq!(s.plan_edges.len(), 5);

    use v1::FindingState::{Assigned, Deferred, Open, Resolved};
    use v1::TriageDisposition as Triage;
    use v1::{Severity, TriageDisposition::FixNow};
    let findings: BTreeMap<&str, &v1::Finding> = s
        .findings
        .values()
        .map(|finding| (finding.summary.as_str(), finding))
        .collect();
    assert_eq!(findings.len(), 4);
    for (summary, lane, state, disposition, severity, reason) in [
        (
            "Rows leak",
            "Map rows",
            Open,
            None,
            Some(Severity::P1),
            None,
        ),
        (
            "Commit races",
            "Commit rows · was running",
            Assigned,
            Some(FixNow),
            Some(Severity::P0),
            Some("Assigned in Umcode: On it"),
        ),
        (
            "Typo",
            "Reader seam",
            Resolved,
            Some(FixNow),
            Some(Severity::P2),
            Some("Closed in Umcode: Fixed"),
        ),
        (
            "Rename later",
            "Plan-wide findings",
            Deferred,
            Some(Triage::Deferred),
            None,
            Some("Deferred in Umcode (D1)"),
        ),
    ] {
        let finding = findings[summary];
        assert_eq!(title(&finding.lane_id), lane, "{summary}");
        assert_eq!(finding.state, Some(state as i32), "{summary}");
        let disposition = disposition.map(|choice| choice as i32);
        assert_eq!(finding.disposition, disposition, "{summary}");
        assert_eq!(finding.severity, severity.map(|s| s as i32), "{summary}");
        assert_eq!(finding.reason.as_deref(), reason, "{summary}");
        let untriaged = s.untriaged(&finding.lane_id).len();
        assert_eq!(untriaged, usize::from(state == Open), "{summary}");
    }
}

/// What the pull request view reads: the lane, its owner and the queue state.
pub fn assert_prs(s: &StoreSnapshot, numbers: &[u64]) {
    use v1::MergeQueueState::{Merged, NotQueued};
    let expected = [
        (11, "Lead the reader · was waiting", "open", NotQueued),
        (12, "Build the reader · was pending", "merged", Merged),
        (13, "Lead the reader · was waiting", "closed", NotQueued),
        (21, "Try the other way · was waiting", "open", NotQueued),
        (31, "Coordinator", "open", NotQueued),
    ];
    let held: BTreeSet<u64> = s.prs.values().map(|pr| pr.number).collect();
    assert_eq!(held, numbers.iter().copied().collect());
    assert_eq!(s.prs.len(), numbers.len());
    for (number, owner, state, queue) in expected {
        if !numbers.contains(&number) {
            continue;
        }
        let pr = &s.prs[&format!("pr-acme/app-{number}")];
        let lane = &s.plan_nodes[&pr.lane_id];
        let title = format!("#{number} Change {number} · {state}");
        assert_eq!(lane.title.as_deref(), Some(title.as_str()));
        assert_eq!(lane.kind, Some(v1::PlanNodeKind::Lane as i32));
        assert_eq!(lane.requires_pr, Some(false));
        assert_eq!(s.agents[&lane.owner].title, owner, "#{number}");
        assert_eq!(id(&pr.gate_ref), lane.id);
        assert_eq!(pr.queue_state, Some(queue as i32), "#{number}");
        let branch = format!("change-{number}");
        assert_eq!((pr.base.as_str(), &pr.branch), ("main", &branch));
        assert_eq!(
            (pr.forge_key.as_str(), pr.repo_id.as_str()),
            ("github", "acme/app")
        );
        assert_eq!((pr.watched, pr.head_sha.as_str()), (false, ""));
    }
}

pub fn assert_transcripts(s: &StoreSnapshot) {
    let texts = |agent: &v1::Agent| transcript(s, &agent.thread_id);
    let says = |speaker: i32, text: &str| (speaker, text.to_owned());
    let root = &s.agents[&mission(s, "Mission main").root_id];
    assert_eq!(
        texts(root),
        [
            says(OWNER, "Ship the importer"),
            says(AGENT, "Planning it now"),
            says(SYSTEM, "Proposal: read, map, commit"),
            says(
                SYSTEM,
                "Umcode plan record: Importer\nD1 Which API? -> gRPC\nReader seam · done"
            ),
            says(
                SYSTEM,
                "Imported from Umcode; nothing was resumed. Agents: 4. \
                 Plan \"Importer\": 6 nodes, 4 unfinished. Its proposed plan is above. \
                 Findings: 4, 1 open. Todos: 7. PRs: 3. Ask the owner before running this plan."
            ),
        ]
    );
    assert_eq!(
        texts(agent(s, "Lead the reader · was waiting")),
        [
            says(OWNER, "Lead the reader work"),
            says(AGENT, "Reader delegated"),
            says(
                SYSTEM,
                "Imported from Umcode; not resumed. Status there: waiting. Role: lead."
            ),
        ]
    );
    assert_eq!(
        texts(agent(s, "Probe the schema · was running")),
        [
            says(OWNER, "Please: Probe the schema"),
            says(AGENT, "Finished: Probe the schema"),
            says(
                SYSTEM,
                "Imported from Umcode; not resumed. Status there: running. Role: db-critic."
            ),
        ]
    );
}
