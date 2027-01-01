// SPDX-License-Identifier: AGPL-3.0-only
//! The one index of which thread is a child, of whom, and in which top-level thread's tree.

mod certainty;
mod evidence;
mod now;
mod place;
mod recover;
mod rows;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use self::evidence::{Caps, Evidence, has_delegated_id};
pub(super) use self::now::is_named_child;
use self::place::place;
use super::assemble::Fork;
use super::raw::Relation;
use super::reader::Reader;
use super::schema::Schema;

/// Where the row of a thread is; a V2 row decides over a V1 row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowSource {
    V2,
    V1,
    /// No thread row, only messages.
    Messages,
}

/// One descendant of a top-level thread under its canonical parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Kin {
    pub id: String,
    pub parent: String,
    /// `Subagent` or `SideChat`.
    pub relation: Relation,
    pub row: RowSource,
    pub deleted: bool,
}

/// Why the tree of a top-level thread may be missing from an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopState {
    Listed,
    ArchivedOrDeleted,
    Settled,
    /// It has only messages, in a database that lists its threads from thread rows.
    Unlisted,
}

struct Tree {
    state: TopState,
    kin: Vec<Kin>,
}

#[derive(Default)]
pub(super) struct Family {
    /// Only tops with at least one descendant.
    trees: HashMap<String, Tree>,
    /// Every child with its top, or None when it is unplaced.
    owners: HashMap<String, Option<String>>,
    ambiguous: HashSet<String>,
    /// Every id whose rows were looked up, the absent ones included.
    settled: HashSet<String>,
    /// Living agents without an owner.
    homeless: usize,
    /// Living agents whose place unread evidence could change; they have no owner either.
    uncertain: usize,
    /// Links that put a child into another tree than its own.
    foreign_links: usize,
    /// Living top-level threads marked settled in V2 and skipped from import.
    settled_tops: usize,
    /// Some evidence was left unread, so an id that is not `settled` may be a child.
    blind: bool,
    partial: bool,
}

impl Family {
    /// Reads all parent evidence once; what stays unread makes the threads it concerns ambiguous.
    pub(super) fn read(main: &Reader<'_>, schema: &Schema, fork: Option<&Fork<'_>>) -> Self {
        Self::read_within(main, schema, fork, Caps::DEFAULT)
    }

    fn read_within(
        main: &Reader<'_>,
        schema: &Schema,
        fork: Option<&Fork<'_>>,
        caps: Caps,
    ) -> Self {
        let evidence = Evidence::read(main, schema, fork, caps);
        main.release_ownership_reserve();
        let family = Self::index(evidence);
        let report = main.report();
        report.lost("umcode_child_placed_elsewhere", None, family.foreign_links);
        if family.partial {
            tracing::warn!(
                reason = "umcode_family_incomplete",
                count = family.ambiguous.len(),
                unread_rows = family.blind
            );
        }
        family
    }

    fn index(evidence: Evidence) -> Self {
        let mut placed = place(&evidence);
        let (mut homeless, mut uncertain) = (0, 0);
        for (id, owner) in &mut placed.owners {
            let is_agent = evidence.relation(id) == Relation::Subagent && !evidence.is_deleted(id);
            if evidence.ambiguous.contains(id) {
                *owner = None;
                uncertain += usize::from(is_agent);
            } else if owner.is_none() {
                homeless += usize::from(is_agent);
            }
        }
        // All below an ambiguous child are ambiguous too, so no kin loses its parent here.
        let trees = placed.kin.into_iter().filter_map(|(top, mut kin)| {
            kin.retain(|kin| !evidence.ambiguous.contains(&kin.id));
            let state = evidence.top_state(&top);
            (!kin.is_empty()).then_some((top, Tree { state, kin }))
        });
        let trees = trees.collect();
        let settled_tops = evidence
            .threads
            .iter()
            .filter(|(id, thread)| {
                thread.settled && !thread.deleted && !thread.archived && !evidence.is_child(id)
            })
            .count();
        let mut settled = evidence.absent;
        settled.extend(evidence.threads.into_keys());
        Self {
            trees,
            owners: placed.owners,
            ambiguous: evidence.ambiguous,
            settled,
            homeless,
            uncertain,
            foreign_links: placed.foreign_links,
            settled_tops,
            blind: evidence.blind,
            partial: evidence.partial,
        }
    }

    /// False for an id that exists nowhere in the source.
    pub(super) fn is_child(&self, id: &str) -> bool {
        self.owners.contains_key(id) || (has_delegated_id(id) && !self.settled.contains(id))
    }

    /// Every descendant of `top`, parents before children, side chats and deleted threads included.
    pub(super) fn children_of(&self, top: &str) -> &[Kin] {
        self.trees.get(top).map_or(&[], |tree| &tree.kin)
    }

    /// The top-level thread whose tree holds `child`.
    #[cfg(test)]
    pub(super) fn owner_of(&self, child: &str) -> Option<&str> {
        self.owners.get(child)?.as_deref()
    }

    /// True when unread evidence could make `id` a child, or a lookup of it was refused.
    pub(super) fn is_ambiguous(&self, id: &str) -> bool {
        self.ambiguous.contains(id) || (self.blind && !self.settled.contains(id))
    }

    /// False when any evidence was left unread, even if lookups by id made up for it.
    pub(super) fn is_complete(&self) -> bool {
        !self.partial
    }

    /// Count of non-deleted, non-archived top-level V2 threads marked settled.
    pub(super) fn settled_tops(&self) -> usize {
        self.settled_tops
    }

    /// Warns about the living agents that no imported tree holds, once per reason.
    pub(super) fn report_unplaced(&self, imported_tops: &HashSet<&str>) {
        let mut counts = BTreeMap::from([
            ("umcode_child_without_parent", self.homeless),
            ("umcode_child_ambiguous", self.uncertain),
        ]);
        for (top, tree) in &self.trees {
            if imported_tops.contains(top.as_str()) {
                continue;
            }
            let reason = match tree.state {
                TopState::ArchivedOrDeleted => "umcode_child_root_archived_or_deleted",
                TopState::Settled => continue,
                TopState::Unlisted => "umcode_child_root_without_row",
                TopState::Listed if self.is_ambiguous(top) => "umcode_child_root_ambiguous",
                TopState::Listed => "umcode_child_root_over_limit",
            };
            let agents = tree
                .kin
                .iter()
                .filter(|kin| kin.relation == Relation::Subagent && !kin.deleted);
            *counts.entry(reason).or_default() += agents.count();
        }
        for (reason, count) in counts {
            if count > 0 {
                tracing::warn!(reason, count);
            }
        }
    }
}
