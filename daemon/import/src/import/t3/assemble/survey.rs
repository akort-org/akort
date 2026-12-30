// SPDX-License-Identifier: AGPL-3.0-only
//! Reads what each listed thread holds, before any budget is applied.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::Source;
use crate::error::Rejection;
use crate::import::snapshots::{MAX_IMPORT_THREADS, MigrationThread, MigrationTurn};
use crate::import::t3::graph::{Forest, ForestCounts, build};
use crate::import::t3::group::Groups;
use crate::import::t3::plan::{RawPlan, read_plan};
use crate::import::t3::prs::{V1_PRS, read_prs};
use crate::import::t3::raw::{AgentSource, KeptAgent, RawGroup, RawThread, Relation};
use crate::import::t3::threads::sql::warn_capped;
use crate::import::t3::threads::{Candidate, Candidates};
use crate::import::t3::todos::{read_proposed_plan, read_todos};
use crate::import::t3::turns::{choose_source, refuses_threads};
use crate::import::umcode::{AgentSlot, LoadedPr, LoadedTodo};

const PLANS: &str = "orchestration_v2_projection_plans";
const RUNS: &str = "orchestration_v2_projection_runs";
/// Side chats of side chats are followed to their conversation up to this many steps.
const MAX_CHAT_STEPS: usize = 64;

/// One listed thread with everything found for it; the slots here index `forest.agents`.
pub(super) struct Mission {
    /// Its outline holds what was found; `kept` is filled by the budget.
    pub thread: MigrationThread,
    pub group: Rc<RawGroup>,
    pub forest: Forest,
    pub plan: Option<RawPlan>,
    /// The root's first, then those of each agent in tree order.
    pub todos: Vec<LoadedTodo>,
    /// Those of the agents in tree order, the root's last.
    pub prs: Vec<LoadedPr>,
    pub proposed_plan: Option<MigrationTurn>,
}

pub(super) struct Survey {
    pub missions: Vec<Mission>,
    pub left: usize,
}

/// Takes the candidates in order until the thread limit, and drops those with nothing to import.
pub(super) fn survey(cx: &Source<'_>, candidates: Candidates) -> Result<Survey, Rejection> {
    let found = candidates.threads.len();
    let mut surveyor = Surveyor {
        cx,
        groups: Groups::new(cx.main, cx.schema),
        plans: cx.schema.has_table(PLANS) && cx.schema.has_table(RUNS),
        check_agents: refuses_threads(cx.schema),
        counts: ForestCounts::default(),
        unplaced: HashMap::new(),
    };
    let mut missions = Vec::new();
    let mut rest = candidates.threads.into_iter();
    while missions.len() < MAX_IMPORT_THREADS
        && let Some(candidate) = rest.next()
    {
        let mission = surveyor.read(candidate)?;
        if mission.thread.message_count > 0 || !mission.thread.outline.is_empty() {
            missions.push(mission);
        }
    }
    surveyor.report(&missions);
    let left = rest.len();
    if left > 0 {
        warn_capped("umcode_threads_capped", "threads", found, missions.len());
    }
    Ok(Survey {
        missions,
        left: left + candidates.left,
    })
}

struct Surveyor<'c> {
    cx: &'c Source<'c>,
    groups: Groups<'c>,
    plans: bool,
    /// The load of an agent may be refused, so the preview must find out.
    check_agents: bool,
    counts: ForestCounts,
    /// Rows a fork leaves to the tree of its group root, by that root.
    unplaced: HashMap<String, u32>,
}

impl Surveyor<'_> {
    fn read(&mut self, candidate: Candidate) -> Result<Mission, Rejection> {
        let Candidate {
            mut thread,
            group_root,
            v2,
        } = candidate;
        let top = thread.thread_id.clone();
        let group = if v2 {
            self.groups.read(&group_root, &top)
        } else {
            Rc::default()
        };
        let mut forest = Forest::default();
        if group.unread {
            thread.outline.agents_unread = true;
        } else if v2 {
            forest = build(&top, &group_root, &group);
            self.count(&forest.counts, &group_root);
            thread.outline.side_chats = side_chats(&top, &group_root, &group);
        }
        thread.outline.agents.found = forest.found();
        if self.check_agents {
            for (_, agent) in agent_threads(&group, &forest.agents) {
                choose_source(self.cx.main, self.cx.schema, &agent.id, 0)?;
            }
        }

        let mut mission = Mission {
            thread,
            group,
            forest,
            plan: None,
            todos: Vec::new(),
            prs: Vec::new(),
            proposed_plan: None,
        };
        if v2 {
            self.read_plan(&mut mission);
            self.read_proposed_plan(&mut mission);
            self.read_todos(&mut mission);
        }
        self.read_prs(&mut mission, v2);
        Ok(mission)
    }

    fn read_plan(&self, mission: &mut Mission) {
        let Some(fork) = &self.cx.fork else {
            return;
        };
        let outline = &mut mission.thread.outline;
        match read_plan(fork.reader, &fork.shape, &mission.thread.thread_id) {
            Ok(Some(plan)) => {
                outline.plan_nodes.found = count(plan.found_nodes);
                outline.findings.found = count(plan.found_findings);
                outline.findings_unread = plan.too_large;
                mission.plan = Some(plan);
            }
            Ok(None) => {}
            Err(_) => outline.unread.plan = true,
        }
    }

    /// Read whole, so preview and commit cannot disagree on whether it is usable.
    fn read_proposed_plan(&self, mission: &mut Mission) {
        if !self.plans {
            return;
        }
        let outline = &mut mission.thread.outline;
        match read_proposed_plan(self.cx.main, &mission.thread.thread_id) {
            Ok(plan) => {
                outline.proposed_plan = plan.turn.is_some();
                outline.unread.proposed_plan = plan.unreadable;
                mission.proposed_plan = plan.turn;
            }
            Err(_) => outline.unread.proposed_plan = true,
        }
    }

    fn read_todos(&self, mission: &mut Mission) {
        let fork = self.cx.fork.as_ref().filter(|fork| fork.shape.todos);
        let fork = fork.map(|fork| fork.reader);
        let main = self.plans.then_some(self.cx.main);
        if fork.is_none() && main.is_none() {
            return;
        }
        let mut unread = 0;
        let agents = agent_threads(&mission.group, &mission.forest.agents);
        let agents = agents.map(|(slot, thread)| (slot, thread.id.as_str()));
        let root = (AgentSlot::Root, mission.thread.thread_id.as_str());
        for (slot, id) in std::iter::once(root).chain(agents) {
            match read_todos(fork, main, id, slot) {
                Ok(mut read) => {
                    mission.todos.append(&mut read.todos);
                    unread += read.unread;
                    mission.thread.outline.unread.todos |= read.unreadable;
                }
                Err(_) => {
                    mission.thread.outline.unread.todos = true;
                    break;
                }
            }
        }
        mission.thread.outline.todos.found = count(mission.todos.len() + unread);
    }

    fn read_prs(&self, mission: &mut Mission, v2: bool) {
        let top = &mission.thread.thread_id;
        let root_linked = if v2 {
            let row = mission.group.threads.iter().find(|row| row.id == *top);
            row.is_none_or(|row| row.has_pr_links)
        } else {
            self.cx.schema.has_table(V1_PRS)
        };
        let agents = agent_threads(&mission.group, &mission.forest.agents);
        let linked: Vec<(String, AgentSlot)> = agents
            .filter(|(_, thread)| thread.has_pr_links)
            .map(|(slot, thread)| (thread.id.clone(), slot))
            .chain(root_linked.then(|| (top.clone(), AgentSlot::Root)))
            .collect();
        if linked.is_empty() {
            return;
        }
        match read_prs(self.cx.main, self.cx.schema, &linked) {
            Ok(links) => {
                mission.thread.outline.prs.found = count(links.prs.len() + links.unread);
                mission.thread.outline.unread.prs = links.unreadable;
                mission.prs = links.prs;
            }
            Err(_) => mission.thread.outline.unread.prs = true,
        }
    }

    fn count(&mut self, counts: &ForestCounts, group_root: &str) {
        let sums = &mut self.counts;
        sums.deleted += counts.deleted;
        sums.duplicate_subs += counts.duplicate_subs;
        sums.orphans += counts.orphans;
        sums.cycles += counts.cycles;
        sums.flattened += counts.flattened;
        sums.missing_children += counts.missing_children;
        sums.foreign_children += counts.foreign_children;
        if counts.unplaced > 0 {
            let most = self.unplaced.entry(group_root.to_owned()).or_default();
            *most = counts.unplaced.max(*most);
        }
    }

    fn report(&self, missions: &[Mission]) {
        let listed: HashSet<&str> = missions
            .iter()
            .map(|mission| mission.thread.thread_id.as_str())
            .collect();
        let homeless = self.unplaced.iter();
        let homeless = homeless.filter(|(root, _)| !listed.contains(root.as_str()));
        let report = self.cx.main.report();
        for (reason, count) in [
            ("umcode_orphans_attached", self.counts.orphans),
            ("umcode_tree_cycle", self.counts.cycles),
            ("umcode_depth_flattened", self.counts.flattened),
            ("umcode_child_thread_missing", self.counts.missing_children),
            ("umcode_child_not_subagent", self.counts.foreign_children),
            (
                "umcode_agents_unplaced",
                homeless.map(|(_, count)| *count).sum(),
            ),
        ] {
            report.lost(reason, None, count as usize);
        }
        tracing::debug!(
            deleted = self.counts.deleted,
            older_rows = self.counts.duplicate_subs,
            "Umcode agent rows that were replaced or deleted"
        );
    }
}

/// The agents that have a thread of their own, with their place in the forest.
fn agent_threads<'g>(
    group: &'g RawGroup,
    agents: &'g [KeptAgent],
) -> impl Iterator<Item = (AgentSlot, &'g RawThread)> {
    let threads = agents.iter().enumerate();
    threads.filter_map(|(at, agent)| match agent.source {
        AgentSource::Thread { thread, .. } => Some((AgentSlot::Child(at), &group.threads[thread])),
        AgentSource::SubOnly { .. } => None,
    })
}

/// Living side chats of this conversation, those of its agents and of other side chats included.
fn side_chats(top: &str, group_root: &str, group: &RawGroup) -> u32 {
    let chats = group
        .threads
        .iter()
        .filter(|thread| thread.relation == Relation::SideChat && !thread.deleted);
    let mut chats = chats.peekable();
    if chats.peek().is_none() {
        return 0;
    }
    let rows: HashMap<&str, &RawThread> = group
        .threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread))
        .collect();
    let owned = chats.filter(|chat| {
        let mut parent = chat.parent.as_deref();
        for _ in 0..MAX_CHAT_STEPS {
            match parent.and_then(|id| rows.get(id)) {
                Some(row) if matches!(row.relation, Relation::Subagent | Relation::SideChat) => {
                    parent = row.parent.as_deref();
                }
                Some(row) => return row.id == top,
                None => break,
            }
        }
        // A broken chain belongs to the group root, like an orphaned agent.
        top == group_root
    });
    count(owned.count())
}

pub(super) fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
