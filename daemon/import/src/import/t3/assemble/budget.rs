// SPDX-License-Identifier: AGPL-3.0-only
//! Splits the limits of one import over all listed threads, whatever is selected later.

use akort_proto::v1::TodoState;

use super::survey::{Mission, count};
use crate::import::commit::tree::MAX_STATE_ENTITIES;
use crate::import::t3::graph::{allocate, cap};
use crate::import::t3::plan_graph::{MAX_PLAN_FINDINGS, PlanLimits, ShapedPlan, shape_plan};
use crate::import::t3::raw::{KeptAgent, TurnShare};
use crate::import::t3::report::Report;
use crate::import::umcode::{AgentSlot, LoadedPr, LoadedTodo};

/// Child agents of one mission.
pub(in crate::import) const MAX_AGENTS: usize = 200;
const MAX_PRS: usize = 32;
const MAX_TODOS: usize = 200;
const MAX_IMPORT_PRS: u32 = 500;
const MAX_IMPORT_FINDINGS: u32 = 1_000;
const MAX_IMPORT_TODOS: u32 = 2_000;
const MAX_CHILD_TURNS: usize = 40;
const MAX_IMPORT_CHILD_TURNS: usize = 15_000;
const MAX_CHILD_BYTES: usize = 96 * 1024;
const MAX_IMPORT_CHILD_BYTES: usize = 32 * 1024 * 1024;

/// What one mission may write.
pub(super) struct Share {
    pub agents: Vec<KeptAgent>,
    /// The kept agent of every agent found, and the nearest kept ancestor of a cut one.
    owners: Vec<(AgentSlot, bool)>,
    pub plan_limits: PlanLimits,
    /// Shaped without node owners, which change no count.
    plan: Option<ShapedPlan>,
    prs: usize,
    /// Indices into `Mission::todos`, ascending.
    todos: Vec<usize>,
}

impl Share {
    pub(super) fn todos(&self, mission: &Mission) -> Vec<LoadedTodo> {
        let todos = self.todos.iter().map(|&at| &mission.todos[at]);
        let owned = todos.map(|todo| LoadedTodo {
            agent: self.owner(todo.agent),
            ..todo.clone()
        });
        owned.collect()
    }

    pub(super) fn prs(&self, mission: &Mission) -> Vec<LoadedPr> {
        let owned = mission.prs[..self.prs].iter().map(|pr| LoadedPr {
            owner: self.owner(pr.owner),
            ..pr.clone()
        });
        owned.collect()
    }

    fn owner(&self, found: AgentSlot) -> AgentSlot {
        match found {
            AgentSlot::Root => AgentSlot::Root,
            AgentSlot::Child(at) => self.owners[at].0,
        }
    }

    fn keeps(&self, found: AgentSlot) -> bool {
        match found {
            AgentSlot::Root => true,
            AgentSlot::Child(at) => self.owners[at].1,
        }
    }
}

pub(super) struct Shares {
    pub missions: Vec<Share>,
    pub turns: TurnShare,
}

/// Decides every count of the import and writes it to the outlines.
pub(super) fn share(missions: &mut [Mission]) -> Shares {
    let findings = split(missions, MAX_IMPORT_FINDINGS, |mission| {
        let found = mission.plan.as_ref().map_or(0, |plan| plan.findings.len());
        found.min(MAX_PLAN_FINDINGS)
    });
    let prs = split(missions, MAX_IMPORT_PRS, |mission| {
        mission.prs.len().min(MAX_PRS)
    });
    let nodes: Vec<usize> = missions
        .iter()
        .zip(&findings)
        .map(|(mission, &findings)| {
            let full = PlanLimits {
                findings,
                ..PlanLimits::FULL
            };
            shape(mission, full).map_or(0, |plan| plan.nodes.len())
        })
        .collect();
    let demand: Vec<u32> = missions
        .iter()
        .zip(prs.iter().zip(&nodes))
        .map(|(mission, (prs, nodes))| {
            count(mission.forest.agents.len().min(MAX_AGENTS) + prs + nodes)
        })
        .collect();
    let state = allocate(&demand, count(MAX_STATE_ENTITIES));

    let mut shares: Vec<Share> = Vec::with_capacity(missions.len());
    for (at, mission) in missions.iter().enumerate() {
        let mut left = state[at] as usize;
        let prs = prs[at].min(left);
        left -= prs;
        let plan_limits = PlanLimits {
            nodes: nodes[at].min(left),
            findings: findings[at],
        };
        left -= plan_limits.nodes;
        let agents = cap(&mission.forest, left);
        shares.push(Share {
            owners: owners(&mission.forest.agents, &agents),
            agents,
            plan: shape(mission, plan_limits),
            plan_limits,
            prs,
            todos: Vec::new(),
        });
    }
    share_todos(missions, &mut shares);

    let mut children = 0;
    for (mission, share) in missions.iter_mut().zip(&shares) {
        children += share.agents.len();
        let outline = &mut mission.thread.outline;
        outline.agents.kept = count(share.agents.len());
        outline.prs.kept = count(share.prs);
        outline.todos.kept = count(share.todos.len());
        if let Some(plan) = &share.plan {
            outline.plan_nodes = plan.node_tally;
            outline.findings = plan.finding_tally;
            outline.plan_damaged = plan.damaged;
        }
    }
    Shares {
        missions: shares,
        turns: turn_share(children),
    }
}

/// The equal share of each of all `children` one import keeps.
pub(in crate::import) fn turn_share(children: usize) -> TurnShare {
    let children = children.max(1);
    TurnShare {
        turns: MAX_CHILD_TURNS.min(MAX_IMPORT_CHILD_TURNS / children),
        bytes: MAX_CHILD_BYTES.min(MAX_IMPORT_CHILD_BYTES / children),
    }
}

fn split(missions: &[Mission], budget: u32, demand: impl Fn(&Mission) -> usize) -> Vec<usize> {
    let demand: Vec<u32> = missions.iter().map(|m| count(demand(m))).collect();
    let shares = allocate(&demand, budget).into_iter();
    shares.map(|share| share as usize).collect()
}

fn shape(mission: &Mission, limits: PlanLimits) -> Option<ShapedPlan> {
    let plan = mission.plan.as_ref()?;
    Some(shape_plan(plan, &|_| None, limits))
}

/// `kept` is a subsequence of `found`, both parents first.
fn owners(found: &[KeptAgent], kept: &[KeptAgent]) -> Vec<(AgentSlot, bool)> {
    let mut next = 0;
    let mut owners: Vec<(AgentSlot, bool)> = Vec::with_capacity(found.len());
    for agent in found {
        let is_kept = kept.get(next).is_some_and(|k| k.source == agent.source);
        let owner = match agent.parent {
            _ if is_kept => AgentSlot::Child(next),
            AgentSlot::Root => AgentSlot::Root,
            AgentSlot::Child(above) => owners[above].0,
        };
        next += usize::from(is_kept);
        owners.push((owner, is_kept));
    }
    owners
}

/// Todos of cut agents are left out; under a cut the open ones come first.
fn share_todos(missions: &[Mission], shares: &mut [Share]) {
    for (mission, share) in missions.iter().zip(&mut *shares) {
        let kept = mission.todos.iter().enumerate();
        let kept = kept.filter(|(_, todo)| share.keeps(todo.agent));
        share.todos = kept.map(|(at, _)| at).collect();
    }
    let demand: Vec<u32> = shares
        .iter()
        .map(|share| count(share.todos.len().min(MAX_TODOS)))
        .collect();
    let limits = allocate(&demand, MAX_IMPORT_TODOS);
    for ((mission, share), limit) in missions.iter().zip(shares).zip(limits) {
        let closed = |at: usize| {
            matches!(
                mission.todos[at].state,
                TodoState::Done | TodoState::Cancelled
            )
        };
        share.todos.sort_by_key(|&at| (closed(at), at));
        share.todos.truncate(limit as usize);
        share.todos.sort_unstable();
    }
}

/// Sums what the limits cut from these missions.
pub(super) fn report_cuts<'a>(
    report: &Report,
    missions: impl Iterator<Item = (&'a Mission, &'a Share)>,
) {
    for (mission, share) in missions {
        let outline = &mission.thread.outline;
        for (reason, tally) in [
            ("umcode_agents_capped", outline.agents),
            ("umcode_todos_capped", outline.todos),
            ("umcode_prs_capped", outline.prs),
        ] {
            report.cut(reason, None, tally.found as usize, tally.kept as usize);
        }
        if let Some(plan) = &share.plan {
            plan.report(report);
        }
        report.lost(
            "umcode_findings_unread",
            None,
            usize::from(outline.findings_unread),
        );
    }
}
