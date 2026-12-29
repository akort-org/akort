// SPDX-License-Identifier: AGPL-3.0-only
//! Result types of an Umcode thread import, shared by the reader, preview and commit.

use akort_proto::v1;

use super::snapshots::{MigrationThread, MigrationTurn};
use super::t3::shown_count;
use crate::error::{Rejection, invalid};

pub(super) const SYSTEM_ROLE: &str = "system";
/// Part of the source path of the notice that counts what was over a limit.
pub(super) const OVER_LIMIT: &str = "#skipped:over_limit:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tally {
    pub found: u32,
    pub kept: u32,
}

/// Work of a thread that exists but could not be read, all or in part; one kind never hides another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnreadWork {
    pub plan: bool,
    pub proposed_plan: bool,
    pub todos: bool,
    pub prs: bool,
}

/// Counts for one top-level thread. Preview fills it; commit refills it with what was written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeOutline {
    pub agents: Tally,
    pub plan_nodes: Tally,
    pub findings: Tally,
    pub todos: Tally,
    pub prs: Tally,
    pub side_chats: u32,
    /// The thread itself is a fork.
    pub fork: bool,
    /// Agent rows existed but could not be read with an index or within the read budget.
    pub agents_unread: bool,
    /// Plan nodes were left out because of a cycle or an unknown prerequisite.
    pub plan_damaged: bool,
    /// The newest proposed plan of the thread, still a draft or active, is imported.
    pub proposed_plan: bool,
    /// The plan was over the read limit, so its findings were neither read nor counted.
    pub findings_unread: bool,
    pub unread: UnreadWork,
    /// The worktree the thread ran in, when no project could be kept for it.
    pub worktree: Option<String>,
}

impl TreeOutline {
    /// True when there is no tree to import; an old worktree alone makes none.
    pub(super) fn is_empty(&self) -> bool {
        let worktree = self.worktree.clone();
        *self
            == Self {
                worktree,
                ..Self::default()
            }
    }

    /// True when a part is unread here that the item detail `shown` does not call unread.
    pub(super) fn is_unread_since(&self, shown: &str) -> bool {
        let shown: Vec<&str> = shown.split(" · ").collect();
        self.unread_parts()
            .any(|part| !shown.contains(&format!("{part} not read").as_str()))
    }

    /// What could not be read, each by the name the user sees.
    pub(super) fn unread_parts(&self) -> impl Iterator<Item = &'static str> {
        let parts = [
            (self.agents_unread, "agents"),
            (self.unread.plan, "plan"),
            (self.findings_unread, "findings"),
            (self.unread.proposed_plan, "proposed plan"),
            (self.unread.todos, "todos"),
            (self.unread.prs, "PRs"),
        ];
        parts
            .into_iter()
            .filter_map(|(is_unread, name)| is_unread.then_some(name))
    }

    pub(super) fn detail_parts(&self) -> Vec<String> {
        // First, so that clipping never cuts what the commit compares.
        let unread = self.unread_parts().map(|part| format!("{part} not read"));
        let mut parts: Vec<String> = unread.collect();
        if self.agents.found > 0 && !self.agents_unread {
            parts.push(counted(self.agents, "agent"));
        }
        if self.plan_nodes.found > 0 {
            parts.push(format!("plan {}", counted(self.plan_nodes, "node")));
        }
        if self.proposed_plan {
            parts.push("proposed plan".to_owned());
        }
        if self.todos.found > 0 {
            parts.push(counted(self.todos, "todo"));
        }
        if self.prs.found > 0 {
            parts.push(counted(self.prs, "PR"));
        }
        if self.side_chats > 0 {
            let plural = if self.side_chats == 1 { "" } else { "s" };
            parts.push(format!(
                "{} side chat{plural} not imported",
                self.side_chats
            ));
        }
        parts
    }
}

fn counted(tally: Tally, noun: &str) -> String {
    let plural = if tally.found == 1 { "" } else { "s" };
    let cut = if tally.kept < tally.found {
        format!(" ({} imported)", tally.kept)
    } else {
        String::new()
    };
    format!("{} {noun}{plural}{cut}", shown_count(tally.found))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSlot {
    Root,
    Child(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedAgent {
    /// Thread id, or `subagent:<id>` when there is no child thread.
    pub source_id: String,
    /// `Child(i)` always has `i` below this agent's own index.
    pub parent: AgentSlot,
    /// Scrubbed and clipped, status suffix included.
    pub title: String,
    /// From the role table only; never `root` or `coordinator`.
    pub role_key: &'static str,
    /// False means Done.
    pub failed: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub native_session_id: Option<String>,
    /// Never empty; the last one is the system note.
    pub turns: Vec<MigrationTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedNode {
    pub title: String,
    pub kind: v1::PlanNodeKind,
    pub done: bool,
    pub owner: Option<AgentSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFinding {
    pub node: usize,
    pub summary: String,
    pub severity: Option<v1::Severity>,
    pub state: v1::FindingState,
    pub disposition: Option<v1::TriageDisposition>,
    pub reason: Option<String>,
    pub revisit_when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedTodo {
    pub agent: AgentSlot,
    pub title: String,
    pub state: v1::TodoState,
    pub reason: Option<String>,
    pub unblock_when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPr {
    pub owner: AgentSlot,
    pub lane_title: String,
    pub forge_key: String,
    pub repo_id: String,
    pub number: u64,
    pub base: String,
    pub branch: String,
    pub merged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedTree {
    pub outline: TreeOutline,
    pub agents: Vec<LoadedAgent>,
    pub plan_title: Option<String>,
    /// Topological order; includes the "Plan-wide findings" node.
    pub plan_nodes: Vec<LoadedNode>,
    /// `(prerequisite, dependent)` with prerequisite below dependent.
    pub plan_edges: Vec<(usize, usize)>,
    pub findings: Vec<LoadedFinding>,
    pub todos: Vec<LoadedTodo>,
    pub prs: Vec<LoadedPr>,
    /// Plan text and plan record, both with `SYSTEM_ROLE`.
    pub root_system: Vec<MigrationTurn>,
}

impl LoadedTree {
    /// Rejects a tree whose indices, plan owners or transcripts break the rules of the field docs.
    pub(super) fn check(&self) -> Result<(), Rejection> {
        let broken = self.broken_rule();
        if let Some(rule) = broken {
            tracing::error!(reason = "umcode_tree_invalid", rule);
            return Err(invalid());
        }
        Ok(())
    }

    fn broken_rule(&self) -> Option<&'static str> {
        let known = |slot: AgentSlot, limit: usize| match slot {
            AgentSlot::Root => true,
            AgentSlot::Child(index) => index < limit,
        };
        let agents = self.agents.len();
        let nodes = self.plan_nodes.len();
        for (index, agent) in self.agents.iter().enumerate() {
            if !known(agent.parent, index) {
                return Some("agent_parent");
            }
            if agent.turns.last().is_none_or(|t| t.role != SYSTEM_ROLE) {
                return Some("agent_note");
            }
        }
        for node in &self.plan_nodes {
            if node.owner.is_some_and(|slot| !known(slot, agents)) {
                return Some("node_owner");
            }
            if node.owner.is_some() && !node.done {
                return Some("unfinished_node_owner");
            }
        }
        if self
            .plan_edges
            .iter()
            .any(|&(from, to)| from >= to || to >= nodes)
        {
            return Some("plan_edge");
        }
        if self.findings.iter().any(|finding| finding.node >= nodes) {
            return Some("finding_node");
        }
        if self.todos.iter().any(|todo| !known(todo.agent, agents)) {
            return Some("todo_agent");
        }
        if self.prs.iter().any(|pr| !known(pr.owner, agents)) {
            return Some("pr_owner");
        }
        None
    }

    /// Agents, plan nodes and one display lane per pull request.
    pub(super) fn state_entities(&self) -> usize {
        self.agents.len() + self.plan_nodes.len() + self.prs.len()
    }
}

/// The thread as the same read found it that loaded its turns, and what that read could not reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSnapshot {
    pub thread: MigrationThread,
    pub notices: Vec<SkippedMarker>,
}

/// A source part that was not read: one always-skipped preview item with a readable title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedMarker {
    pub source_path: String,
    pub item_kind: &'static str,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(parent: AgentSlot) -> LoadedAgent {
        LoadedAgent {
            source_id: "s".into(),
            parent,
            title: "t".into(),
            role_key: "researcher",
            failed: false,
            provider: None,
            model: None,
            native_session_id: None,
            turns: vec![MigrationTurn {
                role: SYSTEM_ROLE.into(),
                text: "note".into(),
                fully_scrubbed: true,
                created_at: None,
            }],
        }
    }

    fn node(done: bool, owner: Option<AgentSlot>) -> LoadedNode {
        LoadedNode {
            title: "n".into(),
            kind: v1::PlanNodeKind::Lane,
            done,
            owner,
        }
    }

    #[test]
    fn check_accepts_earlier_indices_and_names_each_broken_rule() {
        let good = LoadedTree {
            agents: vec![agent(AgentSlot::Root), agent(AgentSlot::Child(0))],
            plan_nodes: vec![node(true, Some(AgentSlot::Child(1))), node(false, None)],
            plan_edges: vec![(0, 1)],
            ..Default::default()
        };
        assert!(good.check().is_ok());
        assert_eq!(good.state_entities(), 4);

        type Break = fn(&mut LoadedTree);
        let cases: [(&str, Break); 9] = [
            ("agent_parent", |t| t.agents[1].parent = AgentSlot::Child(1)),
            ("agent_note", |t| t.agents[0].turns.clear()),
            ("node_owner", |t| {
                t.plan_nodes[0].owner = Some(AgentSlot::Child(2))
            }),
            ("unfinished_node_owner", |t| t.plan_nodes[0].done = false),
            ("plan_edge", |t| t.plan_edges[0] = (1, 1)),
            ("plan_edge", |t| t.plan_edges[0] = (0, 2)),
            ("finding_node", |t| {
                t.findings.push(LoadedFinding {
                    node: 2,
                    summary: String::new(),
                    severity: None,
                    state: v1::FindingState::Open,
                    disposition: None,
                    reason: None,
                    revisit_when: None,
                });
            }),
            ("todo_agent", |t| {
                t.todos.push(LoadedTodo {
                    agent: AgentSlot::Child(2),
                    title: String::new(),
                    state: v1::TodoState::Pending,
                    reason: None,
                    unblock_when: None,
                });
            }),
            ("pr_owner", |t| {
                t.prs.push(LoadedPr {
                    owner: AgentSlot::Child(2),
                    lane_title: String::new(),
                    forge_key: String::new(),
                    repo_id: String::new(),
                    number: 1,
                    base: String::new(),
                    branch: String::new(),
                    merged: false,
                });
            }),
        ];
        for (rule, break_it) in cases {
            let mut tree = good.clone();
            break_it(&mut tree);
            assert_eq!(tree.broken_rule(), Some(rule));
            assert!(tree.check().is_err(), "{rule}");
        }
    }

    #[test]
    fn detail_lists_counts_in_order_and_shows_only_real_cuts() {
        let outline = TreeOutline {
            agents: Tally {
                found: 63,
                kept: 40,
            },
            plan_nodes: Tally {
                found: 45,
                kept: 30,
            },
            todos: Tally {
                found: 12,
                kept: 12,
            },
            prs: Tally { found: 1, kept: 1 },
            side_chats: 3,
            ..Default::default()
        };
        assert_eq!(
            outline.detail_parts().join(" · "),
            "63 agents (40 imported) · plan 45 nodes (30 imported) · 12 todos · 1 PR · 3 side chats not imported"
        );
        let unread = TreeOutline {
            agents_unread: true,
            ..Default::default()
        };
        assert!(!unread.is_empty());
        assert_eq!(unread.detail_parts(), ["agents not read"]);
        assert!(TreeOutline::default().is_empty());
        let moved = TreeOutline {
            worktree: Some("/gone".into()),
            ..Default::default()
        };
        assert!(moved.is_empty());
        let partial = TreeOutline {
            findings_unread: true,
            todos: Tally { found: 2, kept: 2 },
            unread: UnreadWork {
                todos: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            partial.detail_parts(),
            ["findings not read", "todos not read", "2 todos"]
        );
        let shown = "1 message · findings not read · todos not read · 2 todos · claude";
        assert!(!partial.is_unread_since(shown));
        for part in ["plan", "proposed plan", "PRs"] {
            let mut later = partial.clone();
            later.unread.plan = part == "plan";
            later.unread.proposed_plan = part == "proposed plan";
            later.unread.prs = part == "PRs";
            assert!(later.is_unread_since(shown), "{part}");
        }
    }
}
