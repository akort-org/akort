// SPDX-License-Identifier: AGPL-3.0-only
//! Pure agent tree building, capping and budget allocation.
#![allow(dead_code)]

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

use super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, Relation, SourceStatus};
use crate::import::umcode::AgentSlot;

#[cfg(test)]
mod tests;

/// Children of the top-level thread have depth 1.
const MAX_DEPTH: usize = 8;

/// The agents of one top-level thread, parents first, with the counters of irregular rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Forest {
    /// Every living agent of the tree before `cap`; a parent index points into this list.
    pub agents: Vec<KeptAgent>,
    pub counts: ForestCounts,
    /// Indices into `agents`, most worth keeping first.
    priority: Vec<usize>,
}

impl Forest {
    /// Agents found before `cap`; the kept count is the length of its result.
    pub(super) fn found(&self) -> u32 {
        count(self.agents.len())
    }
}

/// Rows of this tree that were not taken as they are, for the caller's warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct ForestCounts {
    /// Deleted threads left out; their children moved to the nearest living ancestor.
    pub deleted: u32,
    /// Rows attached to the root because their parent is missing.
    pub orphans: u32,
    /// Rows attached to the root to break a parent cycle.
    pub cycles: u32,
    /// Orphaned or cyclic rows left to the tree of the group root; set only for a fork.
    pub unplaced: u32,
    /// Older subagent rows ignored in favour of the latest one of the same child thread.
    pub duplicate_subs: u32,
    /// Agents moved up because they were nested too deep.
    pub flattened: u32,
    /// Agents kept as leaves because the child thread they name was not read.
    pub missing_children: u32,
    /// Subagent rows ignored because the thread they name is not a subagent.
    pub foreign_children: u32,
}

struct Row<'g> {
    id: &'g str,
    parent: Option<&'g str>,
    source: AgentSource,
    deleted: bool,
    live: bool,
    updated_at: &'g str,
    duplicate_subs: u32,
    missing_child: bool,
}

impl Row<'_> {
    fn is_thread(&self) -> bool {
        matches!(self.source, AgentSource::Thread { .. })
    }
}

/// The group as rows in id order, so every walk over it is independent of the input order.
struct Index<'g> {
    rows: Vec<Row<'g>>,
    children: HashMap<&'g str, Vec<usize>>,
    foreign_children: HashMap<&'g str, u32>,
    known: HashSet<&'g str>,
}

impl<'g> Index<'g> {
    fn new(top: &'g str, group_root: &'g str, group: &'g RawGroup) -> Self {
        let relations: HashMap<&str, Relation> = group
            .threads
            .iter()
            .map(|thread| (thread.id.as_str(), thread.relation))
            .collect();
        let mut known: HashSet<&str> = relations.keys().copied().collect();
        known.extend([top, group_root]);

        let mut foreign_children = HashMap::new();
        let mut leaves = Vec::new();
        let mut latest: HashMap<&str, (usize, u32)> = HashMap::new();
        for (index, sub) in group.subs.iter().enumerate() {
            let Some(child) = sub.child_thread.as_deref() else {
                leaves.push((index, 0));
                continue;
            };
            if known.contains(child) && relations.get(child) != Some(&Relation::Subagent) {
                *foreign_children
                    .entry(sub.parent_thread.as_str())
                    .or_insert(0) += 1;
                continue;
            }
            latest
                .entry(child)
                .and_modify(|(best, older)| {
                    *older += 1;
                    if started(sub) > started(&group.subs[*best]) {
                        *best = index;
                    }
                })
                .or_insert((index, 0));
        }

        let mut rows = Vec::with_capacity(group.threads.len() + group.subs.len());
        for (index, thread) in group.threads.iter().enumerate() {
            if thread.relation != Relation::Subagent {
                continue;
            }
            let sub = latest.get(thread.id.as_str()).copied();
            rows.push(Row {
                id: &thread.id,
                parent: thread.parent.as_deref(),
                source: AgentSource::Thread {
                    thread: index,
                    sub: sub.map(|(best, _)| best),
                },
                deleted: thread.deleted,
                live: sub.is_some_and(|(best, _)| is_live(group.subs[best].status)),
                updated_at: &thread.updated_at,
                duplicate_subs: sub.map_or(0, |(_, older)| older),
                missing_child: false,
            });
        }
        leaves.extend(
            latest
                .iter()
                .filter(|(child, _)| !known.contains(*child))
                .map(|(_, &chosen)| chosen),
        );
        rows.extend(leaves.into_iter().map(|(index, older)| {
            let sub = &group.subs[index];
            Row {
                id: &sub.id,
                parent: Some(&sub.parent_thread),
                source: AgentSource::SubOnly { sub: index },
                deleted: false,
                live: is_live(sub.status),
                updated_at: &sub.updated_at,
                duplicate_subs: older,
                missing_child: sub.child_thread.is_some(),
            }
        }));
        rows.sort_by_key(|row| (row.id, row.is_thread(), Reverse(row.updated_at)));
        rows.dedup_by_key(|row| (row.id, row.is_thread()));

        let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(index);
            }
        }
        Self {
            rows,
            children,
            foreign_children,
            known,
        }
    }

    fn children_of(&self, id: &str) -> &[usize] {
        self.children.get(id).map_or(&[], Vec::as_slice)
    }
}

struct Builder<'g> {
    index: Index<'g>,
    seen: Vec<bool>,
    queue: VecDeque<(usize, AgentSlot)>,
    agents: Vec<KeptAgent>,
    depths: Vec<usize>,
    emitted: Vec<usize>,
    counts: ForestCounts,
}

impl<'g> Builder<'g> {
    /// Breadth first over the queue; `seen` makes every row count once even on a cycle.
    fn walk(&mut self) {
        while let Some((row, parent)) = self.queue.pop_front() {
            if std::mem::replace(&mut self.seen[row], true) {
                continue;
            }
            let slot = if self.index.rows[row].deleted {
                self.counts.deleted += 1;
                parent
            } else {
                self.emit(row, parent)
            };
            if self.index.rows[row].is_thread() {
                self.expand(self.index.rows[row].id, slot);
            }
        }
    }

    fn expand(&mut self, id: &str, slot: AgentSlot) {
        self.counts.foreign_children += self.index.foreign_children.get(id).copied().unwrap_or(0);
        self.queue
            .extend(self.index.children_of(id).iter().map(|&row| (row, slot)));
    }

    fn emit(&mut self, row: usize, parent: AgentSlot) -> AgentSlot {
        let (parent, depth) = match parent {
            AgentSlot::Root => (AgentSlot::Root, 1),
            AgentSlot::Child(above) if self.depths[above] >= MAX_DEPTH => {
                self.counts.flattened += 1;
                (self.agents[above].parent, MAX_DEPTH)
            }
            AgentSlot::Child(above) => (parent, self.depths[above] + 1),
        };
        let Row {
            source,
            duplicate_subs,
            missing_child,
            ..
        } = self.index.rows[row];
        self.counts.duplicate_subs += duplicate_subs;
        self.counts.missing_children += u32::from(missing_child);
        self.agents.push(KeptAgent { source, parent });
        self.depths.push(depth);
        self.emitted.push(row);
        AgentSlot::Child(self.agents.len() - 1)
    }

    /// Marks everything below other top-level threads, forks and side chats.
    fn exclude(&mut self, mut roots: Vec<&'g str>) {
        while let Some(id) = roots.pop() {
            for &row in self.index.children_of(id) {
                if !std::mem::replace(&mut self.seen[row], true) && self.index.rows[row].is_thread()
                {
                    roots.push(self.index.rows[row].id);
                }
            }
        }
    }

    /// Attaches the rows no tree reached to the root: missing parents first, then one per cycle.
    fn adopt(&mut self) {
        for row in 0..self.seen.len() {
            let parent = self.index.rows[row].parent;
            let orphan = parent.is_none_or(|id| !self.index.known.contains(id));
            if orphan && !self.seen[row] {
                self.counts.orphans += 1;
                self.queue.push_back((row, AgentSlot::Root));
                self.walk();
            }
        }
        for row in 0..self.seen.len() {
            if !self.seen[row] && self.index.rows[row].is_thread() {
                self.counts.cycles += 1;
                self.queue.push_back((row, AgentSlot::Root));
                self.walk();
            }
        }
    }

    fn finish(self) -> Forest {
        let rows = &self.index.rows;
        let mut priority: Vec<usize> = (0..self.agents.len()).collect();
        priority.sort_by_key(|&agent| {
            let row = &rows[self.emitted[agent]];
            (!row.live, Reverse(row.updated_at), row.id, row.is_thread())
        });
        Forest {
            agents: self.agents,
            counts: self.counts,
            priority,
        }
    }
}

/// Builds the tree below `top` without recursion: O(n log n) time and O(n) memory for n rows.
pub(super) fn build(top: &str, group_root: &str, group: &RawGroup) -> Forest {
    let index = Index::new(top, group_root, group);
    let mut builder = Builder {
        seen: vec![false; index.rows.len()],
        index,
        queue: VecDeque::new(),
        agents: Vec::new(),
        depths: Vec::new(),
        emitted: Vec::new(),
        counts: ForestCounts::default(),
    };
    for (seen, row) in builder.seen.iter_mut().zip(&builder.index.rows) {
        *seen = row.is_thread() && row.id == top;
    }
    builder.expand(top, AgentSlot::Root);
    builder.walk();
    let others = group
        .threads
        .iter()
        .filter(|thread| thread.relation != Relation::Subagent)
        .map(|thread| thread.id.as_str())
        .chain([group_root])
        .filter(|&id| id != top)
        .collect();
    builder.exclude(others);
    if top == group_root {
        builder.adopt();
    } else {
        let left = builder.index.rows.iter().zip(&builder.seen);
        builder.counts.unplaced = count(left.filter(|(row, seen)| !row.deleted && !**seen).count());
    }
    builder.finish()
}

/// Keeps at most `limit` agents with all their ancestors, parents first, in O(n * `MAX_DEPTH`).
pub(super) fn cap(forest: &Forest, limit: usize) -> Vec<KeptAgent> {
    let mut keep = vec![false; forest.agents.len()];
    let mut kept = 0;
    let mut chain = Vec::with_capacity(MAX_DEPTH);
    for &agent in &forest.priority {
        if kept >= limit {
            break;
        }
        chain.clear();
        let mut next = AgentSlot::Child(agent);
        while let AgentSlot::Child(index) = next
            && !keep[index]
        {
            chain.push(index);
            next = forest.agents[index].parent;
        }
        if kept + chain.len() <= limit {
            kept += chain.len();
            for &index in &chain {
                keep[index] = true;
            }
        }
    }

    let mut moved = vec![AgentSlot::Root; forest.agents.len()];
    let mut out = Vec::with_capacity(kept);
    for (index, agent) in forest.agents.iter().enumerate() {
        if keep[index] {
            let parent = match agent.parent {
                AgentSlot::Root => AgentSlot::Root,
                AgentSlot::Child(above) => moved[above],
            };
            moved[index] = AgentSlot::Child(out.len());
            out.push(KeptAgent {
                source: agent.source,
                parent,
            });
        }
    }
    out
}

/// Max-min fair shares in O(n log n); an indivisible rest goes to the earliest unmet demands.
pub(super) fn allocate(demand: &[u32], budget: u32) -> Vec<u32> {
    let mut order: Vec<usize> = (0..demand.len()).collect();
    order.sort_by_key(|&index| (demand[index], Reverse(index)));
    let mut shares = vec![0; demand.len()];
    let mut left = budget;
    for (done, &index) in order.iter().enumerate() {
        let share = demand[index].min(left / count(demand.len() - done));
        shares[index] = share;
        left -= share;
    }
    shares
}

/// Later runs win by start time; delivery updates also touch old rows.
fn started(sub: &RawSub) -> (&str, &str) {
    let at = sub.started_at.as_deref().unwrap_or(&sub.updated_at);
    (at, &sub.id)
}

fn is_live(status: SourceStatus) -> bool {
    matches!(
        status,
        SourceStatus::Pending | SourceStatus::Running | SourceStatus::Waiting
    )
}

fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
