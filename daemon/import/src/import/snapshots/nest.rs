// SPDX-License-Identifier: AGPL-3.0-only
//! Links the session files of one scan into agent trees and splits the import limits over the kept roots.

mod load;
#[cfg(test)]
mod tests;

use std::cmp::Reverse;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};

use super::super::source::SourceKind;
use super::super::t3::{MAX_AGENTS, allocate};
use super::super::umcode::{AgentSlot, SkippedMarker, Tally};
use super::time::parse_timestamp_ms;
use super::title::clip_clean;
use super::types::{MigrationPlan, MigrationThread};
use super::{MAX_DEPTH, MAX_DETAIL_BYTES};
use crate::import::commit::tree::MAX_STATE_ENTITIES;

#[cfg(test)]
use load::load_trees;
pub(super) use load::{ChildFormat, Recheck, TreeLoader};

const MANAGED_NOTICE: &str = "notice:umcode_managed_sessions";

/// Names a session or agent within one scan: Codex uses an empty scope, Claude Code the session for its agents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct NodeKey {
    scope: String,
    id: String,
}

impl NodeKey {
    pub(super) fn new(scope: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            id: id.into(),
        }
    }
}

/// What a child file says about itself; a load refuses the file when it says something else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub source_id: String,
    /// The parent or session this file names, as it names it.
    pub claim: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChildHead {
    pub identity: Identity,
    /// What the scan was charged until it knew the identity; a load needs as much to check it again.
    pub identity_bytes: u64,
    /// `None` makes the child an orphan.
    pub parent: Option<NodeKey>,
    /// Already cleaned and clipped, as `envelope::thread_title` returns it.
    pub title: Option<String>,
    /// As the source spells it.
    pub role_name: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Only an id that is the child's own; Claude Code files carry the id of their parent.
    pub native_session_id: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug)]
pub(super) enum NodeKind {
    Root {
        thread: Box<MigrationThread>,
        /// `Opening::is_ownership_unknown`.
        ownership_unknown: bool,
    },
    /// Started by Umcode; left out with everything below it.
    Managed,
    Child(Box<ChildHead>),
}

/// One readable session file.
#[derive(Debug)]
pub(super) struct SessionNode {
    pub key: NodeKey,
    pub rel_path: String,
    pub mtime_ns: i64,
    pub kind: NodeKind,
}

impl SessionNode {
    fn rank(&self) -> (i64, &str) {
        (self.mtime_ns, self.rel_path.as_str())
    }

    fn claim(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Child(head) => head.identity.claim.as_deref(),
            NodeKind::Root { .. } | NodeKind::Managed => None,
        }
    }
}

/// A kept child agent and the place it has in the tree of its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Child {
    pub rel_path: String,
    pub head: ChildHead,
    /// `Child(i)` always has `i` below this child's own index.
    parent: AgentSlot,
    /// 1 for a child of the root.
    depth: usize,
}

#[derive(Debug, Default)]
struct Nested {
    found: u32,
    /// Parents first.
    children: Vec<Child>,
}

/// The kept children of every root of one scan, by the source path of the root.
#[derive(Debug, Default)]
pub(super) struct ChildMap {
    roots: BTreeMap<String, Nested>,
}

/// Collects the files of one scan, one per key: the newest, then the one with the greatest path.
pub(super) struct Nest {
    source: SourceKind,
    max_roots: usize,
    nodes: BTreeMap<NodeKey, SessionNode>,
    counts: Counts,
}

/// Children by the key of their parent. Taking a list out visits every child at most once.
type Links = HashMap<NodeKey, Vec<(NodeKey, Child)>>;

impl Nest {
    pub(super) fn new(source: SourceKind, max_roots: usize) -> Self {
        Self {
            source,
            max_roots,
            nodes: BTreeMap::new(),
            counts: Counts::default(),
        }
    }

    pub(super) fn add(&mut self, node: SessionNode) {
        match self.nodes.entry(node.key.clone()) {
            Entry::Vacant(free) => {
                free.insert(node);
            }
            Entry::Occupied(mut held) => {
                self.counts.superseded += 1;
                self.counts.claims_differ += usize::from(held.get().claim() != node.claim());
                if node.rank() > held.get().rank() {
                    held.insert(node);
                }
            }
        }
    }

    /// Counts a file whose header does not tell what it is.
    pub(super) fn add_unread(&mut self) {
        self.counts.unread += 1;
    }

    /// Counts subagent files that were found without their session and not read.
    pub(super) fn add_orphans(&mut self, count: usize) {
        self.counts.orphans += count;
    }

    /// The roots kept so far, newest first; complete once every root file was added.
    pub(super) fn kept_roots(&self) -> Vec<&SessionNode> {
        let mut roots: Vec<&SessionNode> = self
            .nodes
            .values()
            .filter(|node| matches!(node.kind, NodeKind::Root { .. }))
            .collect();
        roots.sort_by(|a, b| {
            let newest = b.mtime_ns.cmp(&a.mtime_ns);
            newest.then_with(|| a.rel_path.cmp(&b.rel_path))
        });
        roots.truncate(self.max_roots);
        roots
    }

    /// Adds the kept roots with their agent counts to the plan, and a notice about managed sessions.
    pub(super) fn finish(self, plan: &mut MigrationPlan) -> ChildMap {
        let (children, managed) = self.link(plan);
        if managed > 0 {
            let plural = if managed == 1 { "" } else { "s" };
            plan.markers.push(SkippedMarker {
                source_path: MANAGED_NOTICE.to_owned(),
                item_kind: "notice",
                title: format!(
                    "{managed} session{plural} started by Umcode left out; import them from T3 Code"
                ),
            });
        }
        children
    }

    /// Like `finish` for a single chosen file: without a notice, a plan with no thread refuses it.
    pub(super) fn finish_file(self, plan: &mut MigrationPlan) -> ChildMap {
        self.link(plan).0
    }

    /// The kept children, and the number of managed sessions with everything below them.
    fn link(self, plan: &mut MigrationPlan) -> (ChildMap, usize) {
        let mut counts = self.counts;
        let mut roots = Vec::new();
        let mut managed = Vec::new();
        let mut links = Links::new();
        for (key, node) in self.nodes {
            match node.kind {
                NodeKind::Root {
                    thread,
                    ownership_unknown,
                } => roots.push((
                    (Reverse(node.mtime_ns), node.rel_path),
                    key,
                    thread,
                    ownership_unknown,
                )),
                NodeKind::Managed => {
                    plan.managed_paths.push(format!("thread:{}", node.rel_path));
                    managed.push(key);
                }
                NodeKind::Child(head) => match head.parent.clone() {
                    Some(parent) => links.entry(parent).or_default().push((
                        key,
                        Child {
                            rel_path: node.rel_path,
                            head: *head,
                            parent: AgentSlot::Root,
                            depth: 1,
                        },
                    )),
                    None => counts.orphans += 1,
                },
            }
        }
        roots.sort_by(|a, b| a.0.cmp(&b.0));
        let over_limit = roots.split_off(roots.len().min(self.max_roots));

        counts.managed = managed.len();
        for key in managed {
            counts.managed += take_tree(&mut links, key).len();
        }
        counts.roots_over_limit = over_limit.len();
        for (_, key, ..) in over_limit {
            counts.parents_over_limit += take_tree(&mut links, key).len();
        }
        let mut kept = Vec::with_capacity(roots.len());
        for (_, key, thread, ownership_unknown) in roots {
            counts.ownership_unknown += usize::from(ownership_unknown);
            kept.push((*thread, take_tree(&mut links, key)));
        }
        // What no root reaches has an unknown parent or is part of a cycle.
        counts.orphans += links.values().map(Vec::len).sum::<usize>();

        let children = share(kept, plan, &mut counts);
        counts.report(self.source);
        (children, counts.managed)
    }
}

/// Everything below `top`, breadth first, so parents come before their children in any prefix.
fn take_tree(links: &mut Links, top: NodeKey) -> Vec<Child> {
    let mut queue = VecDeque::from([(top, AgentSlot::Root, 1)]);
    let mut tree = Vec::new();
    while let Some((key, parent, depth)) = queue.pop_front() {
        let mut below = links.remove(&key).unwrap_or_default();
        below.sort_by_cached_key(|(_, child)| {
            let at = child.head.created_at.as_deref();
            let at = at.and_then(parse_timestamp_ms).unwrap_or(i64::MAX);
            (at, child.rel_path.clone())
        });
        for (key, child) in below {
            queue.push_back((key, AgentSlot::Child(tree.len()), depth + 1));
            tree.push(Child {
                parent,
                depth,
                ..child
            });
        }
    }
    tree
}

/// Decides the counts for all kept roots, whatever is selected later, so a commit writes what the preview shows.
fn share(
    roots: Vec<(MigrationThread, Vec<Child>)>,
    plan: &mut MigrationPlan,
    counts: &mut Counts,
) -> ChildMap {
    let demand: Vec<u32> = roots
        .iter()
        .map(|(_, tree)| {
            let reachable = tree.partition_point(|child| child.depth <= MAX_DEPTH);
            count(reachable.min(MAX_AGENTS))
        })
        .collect();
    let shares = allocate(&demand, count(MAX_STATE_ENTITIES));
    let mut map = ChildMap::default();
    for ((mut thread, mut children), share) in roots.into_iter().zip(shares) {
        let found = children.len();
        children.truncate(share as usize);
        counts.agents_found += found;
        counts.agents_kept += children.len();
        if found > 0 {
            thread.outline.agents = Tally {
                found: count(found),
                kept: count(children.len()),
            };
            let mut parts = thread.outline.detail_parts();
            parts.push(std::mem::take(&mut thread.detail));
            thread.detail = clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES);
            let nested = Nested {
                found: count(found),
                children,
            };
            map.roots.insert(thread.source_path.clone(), nested);
        }
        plan.threads.push(thread);
    }
    map
}

fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// What one scan left out, logged once per reason.
#[derive(Default)]
struct Counts {
    managed: usize,
    ownership_unknown: usize,
    superseded: usize,
    claims_differ: usize,
    unread: usize,
    orphans: usize,
    roots_over_limit: usize,
    parents_over_limit: usize,
    agents_found: usize,
    agents_kept: usize,
}

impl Counts {
    fn report(&self, source: SourceKind) {
        let is_codex = source == SourceKind::Codex;
        let source = source.as_str();
        let superseded = if is_codex {
            "codex_rollout_superseded"
        } else {
            "claude_session_superseded"
        };
        for (reason, count) in [
            ("umcode_managed_skipped", self.managed),
            ("umcode_ownership_unknown", self.ownership_unknown),
            (superseded, self.superseded),
            ("session_parent_claims_differ", self.claims_differ),
            ("session_unread", self.unread),
            ("session_over_limit", self.roots_over_limit),
            ("subagent_parent_over_limit", self.parents_over_limit),
        ] {
            if count > 0 {
                tracing::warn!(reason, source, count);
            }
        }
        if self.orphans > 0 {
            let reason = if is_codex {
                "codex_subagent_orphan"
            } else {
                "claude_subagent_orphan"
            };
            tracing::info!(reason, source, count = self.orphans);
        }
        if self.agents_kept < self.agents_found {
            tracing::warn!(
                reason = "subagents_over_limit",
                source,
                found = self.agents_found,
                kept = self.agents_kept
            );
        }
    }
}
