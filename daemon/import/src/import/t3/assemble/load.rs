// SPDX-License-Identifier: AGPL-3.0-only
//! Loads one selected thread with the tree its share allows.

use std::collections::HashMap;

use super::Source;
use super::budget::Share;
use super::survey::Mission;
use crate::error::Rejection;
use crate::import::consistency::unread;
use crate::import::snapshots::LoadedThreadTurns;
use crate::import::t3::agents::{AgentTotals, load_agents};
use crate::import::t3::group::reread_subs;
use crate::import::t3::plan_graph::shape_plan;
use crate::import::t3::raw::TurnShare;
use crate::import::t3::roles::{RoleSource, Roles};
use crate::import::t3::turns::{earlier_note, load_one_thread};
use crate::import::umcode::{AgentSlot, LoadedTree};

pub(super) struct Loader<'c> {
    cx: &'c Source<'c>,
    roles: Roles<'c>,
    turns: TurnShare,
    root: TurnShare,
    totals: AgentTotals,
    /// The survey is older than this read, so the state of its agents is read again.
    pub(super) rereads_agents: bool,
}

impl<'c> Loader<'c> {
    pub(super) fn new(cx: &'c Source<'c>, turns: TurnShare, root: TurnShare) -> Self {
        let roles = cx.fork.as_ref().map(|fork| RoleSource {
            reader: fork.reader,
            inheritance: fork.shape.roles,
        });
        Self {
            cx,
            roles: Roles::new(roles),
            turns,
            root,
            totals: AgentTotals::default(),
            rereads_agents: false,
        }
    }

    pub(super) fn warn(&self) {
        self.totals.warn();
    }

    /// None when the tree of an earlier survey no longer fits its agents.
    pub(super) fn load(
        &mut self,
        mission: &Mission,
        share: &Share,
    ) -> Result<Option<LoadedThreadTurns>, Rejection> {
        let (main, schema) = (self.cx.main, self.cx.schema);
        let top = &mission.thread.thread_id;
        let mut loaded = load_one_thread(main, schema, top, &self.root)?;
        if mission.thread.outline.is_empty() {
            // Without a tree there is no root note to tell this.
            loaded.turns.extend(earlier_note(loaded.truncated_earlier));
            return Ok(Some(loaded));
        }

        let mut tree = LoadedTree {
            outline: mission.thread.outline.clone(),
            todos: share.todos(mission),
            prs: share.prs(mission),
            ..LoadedTree::default()
        };
        let mut reread = None;
        if self.rereads_agents {
            reread = reread_subs(self.cx, &mission.group, &share.agents).map_err(|_| unread())?;
            if reread.is_none() {
                return Ok(None);
            }
        }
        tree.agents = load_agents(
            main,
            schema,
            &self.roles,
            reread.as_ref().unwrap_or(&mission.group),
            &share.agents,
            &self.turns,
            &mut self.totals,
        )?;
        tree.root_system.extend(mission.proposed_plan.clone());
        if let Some(plan) = &mission.plan {
            let done: HashMap<&str, AgentSlot> = tree
                .agents
                .iter()
                .enumerate()
                .filter(|(_, agent)| !agent.failed)
                .map(|(at, agent)| (agent.source_id.as_str(), AgentSlot::Child(at)))
                .collect();
            let shaped = shape_plan(plan, &|id| done.get(id).copied(), share.plan_limits);
            tree.plan_title = Some(shaped.title);
            tree.plan_nodes = shaped.nodes;
            tree.plan_edges = shaped.edges;
            tree.findings = shaped.findings;
            tree.root_system.extend(shaped.record);
        }
        loaded.tree = Some(Box::new(tree));
        Ok(Some(loaded))
    }
}
