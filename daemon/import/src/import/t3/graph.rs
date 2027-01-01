// SPDX-License-Identifier: AGPL-3.0-only
//! Pure agent tree building, capping and budget allocation.

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};

use super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, Relation};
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
    /// Deleted agents left out; their children moved to the nearest living ancestor.
    pub deleted: u32,
    /// Settled agents left out; their live children moved to the nearest living ancestor.
    pub settled: u32,
    /// Agents moved up because they were below a side chat, which is not imported.
    pub from_side_chats: u32,
    /// Older subagent rows ignored in favour of the latest one of the same child thread.
    pub duplicate_subs: u32,
    /// Agents moved up because they were nested too deep.
    pub flattened: u32,
    /// Agents kept as leaves because the child thread they name is nowhere in the source.
    pub missing_children: u32,
    /// Living agents whose parents do not lead to the top-level thread.
    pub unreached: u32,
}

/// What becomes of a row; the children of one that is not an agent move up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Agent,
    Deleted,
    Settled,
    SideChat,
}

struct Row<'g> {
    id: &'g str,
    parent: Option<&'g str>,
    source: AgentSource,
    fate: Fate,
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
}

impl<'g> Index<'g> {
    fn new(group: &'g RawGroup) -> Self {
        let (mut latest, mut leaves) = partition_subs(&group.subs);

        let mut rows = Vec::with_capacity(group.threads.len() + group.subs.len());
        for (index, thread) in group.threads.iter().enumerate() {
            let sub = latest.remove(thread.id.as_str());
            let live = sub.is_some_and(|(best, _)| group.subs[best].status.is_live());
            rows.push(Row {
                id: &thread.id,
                parent: thread.parent.as_deref(),
                source: AgentSource::Thread {
                    thread: index,
                    sub: sub.map(|(best, _)| best),
                },
                fate: match thread.relation {
                    Relation::SideChat => Fate::SideChat,
                    _ if thread.deleted => Fate::Deleted,
                    _ if !live => Fate::Settled,
                    _ => Fate::Agent,
                },
                live,
                updated_at: &thread.updated_at,
                duplicate_subs: sub.map_or(0, |(_, older)| older),
                missing_child: false,
            });
        }
        leaves.extend(latest.into_values());
        rows.extend(leaves.into_iter().map(|(index, older)| {
            let sub = &group.subs[index];
            let live = sub.status.is_live();
            Row {
                id: &sub.id,
                parent: Some(&sub.parent_thread),
                source: AgentSource::SubOnly { sub: index },
                fate: if live { Fate::Agent } else { Fate::Settled },
                live,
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
        Self { rows, children }
    }
}

/// One row on its way into the tree, below the nearest agent above it.
struct Step {
    row: usize,
    parent: AgentSlot,
    /// There is a side chat between the row and that agent.
    from_side_chat: bool,
}

struct Builder<'g> {
    index: Index<'g>,
    queue: VecDeque<Step>,
    agents: Vec<KeptAgent>,
    depths: Vec<usize>,
    emitted: Vec<usize>,
    counts: ForestCounts,
}

impl Builder<'_> {
    /// Breadth first; it ends because each row has one parent and `top` is no row.
    fn walk(&mut self, top: &str) {
        self.expand(top, AgentSlot::Root, false);
        while let Some(step) = self.queue.pop_front() {
            let Row { id, fate, .. } = self.index.rows[step.row];
            let is_thread = self.index.rows[step.row].is_thread();
            let (slot, from_side_chat) = match fate {
                Fate::Agent => {
                    self.counts.from_side_chats += u32::from(step.from_side_chat);
                    (self.emit(step.row, step.parent), false)
                }
                Fate::Deleted => {
                    self.counts.deleted += 1;
                    (step.parent, step.from_side_chat)
                }
                Fate::Settled => {
                    self.counts.settled += 1;
                    (step.parent, step.from_side_chat)
                }
                Fate::SideChat => (step.parent, true),
            };
            if is_thread {
                self.expand(id, slot, from_side_chat);
            }
        }
    }

    fn expand(&mut self, id: &str, parent: AgentSlot, from_side_chat: bool) {
        let rows = self.index.children.get(id).into_iter().flatten();
        self.queue.extend(rows.map(|&row| Step {
            row,
            parent,
            from_side_chat,
        }));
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

    fn finish(mut self) -> Forest {
        let rows = &self.index.rows;
        let agents = rows.iter().filter(|row| row.fate == Fate::Agent).count();
        self.counts.unreached = count(agents - self.agents.len());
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
pub(super) fn build(top: &str, group: &RawGroup) -> Forest {
    let mut builder = Builder {
        index: Index::new(group),
        queue: VecDeque::new(),
        agents: Vec::new(),
        depths: Vec::new(),
        emitted: Vec::new(),
        counts: ForestCounts::default(),
    };
    builder.walk(top);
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
pub(in crate::import) fn allocate(demand: &[u32], budget: u32) -> Vec<u32> {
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

type SubSlot = (usize, u32);

/// Latest subagent row per `child_thread`, plus rows with no `child_thread`.
pub(super) fn latest_subs(subs: &[RawSub]) -> HashMap<&str, SubSlot> {
    partition_subs(subs).0
}

fn partition_subs(subs: &[RawSub]) -> (HashMap<&str, SubSlot>, Vec<SubSlot>) {
    let mut leaves = Vec::new();
    let mut latest: HashMap<&str, SubSlot> = HashMap::new();
    for (index, sub) in subs.iter().enumerate() {
        let Some(child) = sub.child_thread.as_deref() else {
            leaves.push((index, 0));
            continue;
        };
        latest
            .entry(child)
            .and_modify(|(best, older)| {
                *older += 1;
                if started(sub) > started(&subs[*best]) {
                    *best = index;
                }
            })
            .or_insert((index, 0));
    }
    (latest, leaves)
}

/// Later runs win by start time; delivery updates also touch old rows.
fn started(sub: &RawSub) -> (&str, &str) {
    let at = sub.started_at.as_deref().unwrap_or(&sub.updated_at);
    (at, &sub.id)
}

fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
