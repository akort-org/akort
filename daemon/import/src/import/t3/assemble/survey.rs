// SPDX-License-Identifier: AGPL-3.0-only
//! Reads what each listed thread holds, before any budget is applied.

use std::collections::HashSet;

use super::Source;
use crate::error::Rejection;
use crate::import::snapshots::{MAX_IMPORT_THREADS, MigrationThread, MigrationTurn};
use crate::import::t3::family::Kin;
use crate::import::t3::graph::{Forest, ForestCounts, build};
use crate::import::t3::group::Groups;
use crate::import::t3::plan::{RawPlan, read_plan};
use crate::import::t3::prs::{V1_PRS, read_prs};
use crate::import::t3::raw::{AgentSource, KeptAgent, RawGroup, RawThread, Relation};
use crate::import::t3::threads::sql::{V2_THREADS, warn_capped};
use crate::import::t3::threads::{Candidate, Candidates};
use crate::import::t3::todos::{read_proposed_plan, read_todos};
use crate::import::t3::turns::{choose_source, refuses_threads};
use crate::import::umcode::{AgentSlot, LoadedPr, LoadedTodo};

const PLANS: &str = "orchestration_v2_projection_plans";
const RUNS: &str = "orchestration_v2_projection_runs";

/// One listed thread with everything found for it; the slots here index `forest.agents`.
pub(super) struct Mission {
    /// Its outline holds what was found; `kept` is filled by the budget.
    pub thread: MigrationThread,
    pub group: RawGroup,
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
        groups: Groups::new(cx),
        plans: cx.schema.has_table(PLANS) && cx.schema.has_table(RUNS),
        check_agents: refuses_threads(cx.schema),
        counts: ForestCounts::default(),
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
}

impl Surveyor<'_> {
    fn read(&mut self, candidate: Candidate) -> Result<Mission, Rejection> {
        let mut thread = candidate.thread;
        let top = thread.thread_id.as_str();
        let group = self.groups.read(top);
        let mut forest = Forest::default();
        if group.unread {
            thread.outline.agents_unread = true;
            let kin = self.cx.family.children_of(top).iter();
            let agents = kin.filter(|kin| kin.relation == Relation::Subagent && !kin.deleted);
            let report = self.cx.main.report();
            report.lost("umcode_agents_unread", None, agents.count());
        } else {
            forest = build(top, &group);
            self.count(&forest.counts);
            thread.outline.side_chats = side_chats(self.cx.family.children_of(top));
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
        self.read_plan(&mut mission);
        self.read_proposed_plan(&mut mission);
        self.read_todos(&mut mission);
        self.read_prs(&mut mission);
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

    fn read_prs(&self, mission: &mut Mission) {
        let top = &mission.thread.thread_id;
        let schema = self.cx.schema;
        // The PR reader looks for a V2 row first, and only a payload can hold its links.
        let root_linked = if schema.has_table(V2_THREADS) {
            schema.has(V2_THREADS, "payload_json")
        } else {
            schema.has_table(V1_PRS)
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

    fn count(&mut self, counts: &ForestCounts) {
        let sums = &mut self.counts;
        sums.deleted += counts.deleted;
        sums.settled += counts.settled;
        sums.from_side_chats += counts.from_side_chats;
        sums.duplicate_subs += counts.duplicate_subs;
        sums.flattened += counts.flattened;
        sums.missing_children += counts.missing_children;
        sums.unreached += counts.unreached;
    }

    fn report(&self, missions: &[Mission]) {
        let imported: HashSet<&str> = missions
            .iter()
            .map(|mission| mission.thread.thread_id.as_str())
            .collect();
        self.cx.family.report_unplaced(&imported);
        let report = self.cx.main.report();
        for (reason, count) in [
            ("umcode_side_chat_agents_moved", self.counts.from_side_chats),
            ("umcode_depth_flattened", self.counts.flattened),
            ("umcode_child_thread_missing", self.counts.missing_children),
            ("umcode_agents_unreached", self.counts.unreached),
        ] {
            report.lost(reason, None, count as usize);
        }
        if self.counts.settled > 0 {
            tracing::info!(
                reason = "umcode_settled_agents_skipped",
                count = self.counts.settled,
                "Skipped settled Umcode subagents during import"
            );
        }
        tracing::debug!(
            deleted = self.counts.deleted,
            settled = self.counts.settled,
            older_rows = self.counts.duplicate_subs,
            "Umcode agent rows that were replaced, settled or deleted"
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
fn side_chats(kin: &[Kin]) -> u32 {
    let chats = kin
        .iter()
        .filter(|kin| kin.relation == Relation::SideChat && !kin.deleted);
    count(chats.count())
}

pub(super) fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
