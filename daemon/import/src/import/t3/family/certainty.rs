// SPDX-License-Identifier: AGPL-3.0-only
//! Tells which places a full read could not change.
//!
//! A place is certain when every link up to a top is an existing lineage parent or was chosen after the rows of its child were looked up; every other thread is looked up, and a child that stays uncertain is ambiguous.

use std::collections::{HashMap, HashSet};

use super::evidence::{Collector, Evidence, SUBAGENT_ROW};
use super::place::place;

/// What a lookup of the member and subagent rows of one thread left unread.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gap {
    /// Subagent rows older than the ones it read.
    Older,
    /// All rows of at least one of the two tables.
    Rows,
}

impl Collector<'_> {
    /// The threads whose rows could still change a place.
    pub(super) fn pending(&self) -> Vec<String> {
        let found = &self.found;
        let is_asked = |id: &str| self.asked.contains(id);
        let fixed = anchored(
            found,
            |top| is_asked(top) || found.is_fork(top),
            |child, strength| strength == 0 || is_asked(child),
        );
        let open = found
            .order
            .iter()
            .filter(|id| !fixed.contains(id.as_str()) && !is_asked(id) && !found.is_fork(id));
        open.cloned().collect()
    }

    /// Calls every child ambiguous whose place a full read could change.
    pub(super) fn judge(&mut self) {
        let unsure = self.unsure_children();
        self.found.ambiguous.extend(unsure);
    }

    fn unsure_children(&self) -> Vec<String> {
        let found = &self.found;
        let unread = &self.unread;
        let has_unseen = unread.v2 || unread.v1 || unread.members;
        if !has_unseen && self.gaps.is_empty() && found.ambiguous.is_empty() {
            return Vec::new();
        }
        let sure = anchored(
            found,
            |_| true,
            |child, strength| self.is_sure_link(child, strength),
        );
        let ids = found.order.iter().map(String::as_str);
        let rest: Vec<&str> = ids
            .filter(|id| found.is_child(id) && !sure.contains(id))
            .collect();
        let parts = parts(found, &rest);
        let mut unsure = HashSet::new();
        let mut named_by: HashMap<usize, Vec<usize>> = HashMap::new();
        for id in &rest {
            let part = parts[id];
            let parents = found.parents(id);
            let parent = parents.first();
            let hangs_loose = parent.is_some_and(|(_, parent)| !parts.contains_key(parent));
            let has_gap = self.gaps.contains_key(*id) || found.ambiguous.contains(*id);
            if hangs_loose || has_gap || self.names_unlocated(id) {
                unsure.insert(part);
            }
            for (_, parent) in &parents {
                if let Some(&other) = parts.get(parent)
                    && other != part
                {
                    named_by.entry(other).or_default().push(part);
                }
            }
        }
        // A thread that was not seen, or whose own place is open, may name the root that rescues a part.
        if has_unseen || !found.ambiguous.is_empty() || !unsure.is_empty() {
            let adrift = place(found).adrift;
            let adrift = rest.iter().filter(|id| adrift.contains(**id));
            unsure.extend(adrift.map(|id| parts[id]));
        }
        let mut queue: Vec<usize> = unsure.iter().copied().collect();
        while let Some(part) = queue.pop() {
            for &next in named_by.get(&part).into_iter().flatten() {
                if unsure.insert(next) {
                    queue.push(next);
                }
            }
        }
        let children = rest.iter().filter(|id| unsure.contains(&parts[*id]));
        children.map(|id| (*id).to_owned()).collect()
    }

    /// True when no unread row could name a stronger parent for `child`.
    fn is_sure_link(&self, child: &str, strength: u8) -> bool {
        let found = &self.found;
        let is_read = match self.gaps.get(child) {
            None => true,
            Some(Gap::Older) => strength <= SUBAGENT_ROW,
            Some(Gap::Rows) => strength < SUBAGENT_ROW,
        };
        let named = found.named(child).into_iter().map(|(_, parent)| parent);
        let mut stronger = named.take_while(|parent| !found.threads.contains_key(*parent));
        is_read
            && !found.ambiguous.contains(child)
            && !stronger.any(|parent| found.ambiguous.contains(parent))
    }

    /// True when nobody knows whether a parent named for `id` exists.
    fn names_unlocated(&self, id: &str) -> bool {
        let found = &self.found;
        let mut named = found.named(id).into_iter();
        named.any(|(_, id)| !found.threads.contains_key(id) && found.ambiguous.contains(id))
    }
}

/// The accepted tops and all children that accepted links, each the strongest of its child, tie to one.
fn anchored(
    found: &Evidence,
    accept_top: impl Fn(&str) -> bool,
    accept_link: impl Fn(&str, u8) -> bool,
) -> HashSet<&str> {
    let mut kids: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut queue = Vec::new();
    for id in &found.order {
        if !found.is_child(id) {
            if accept_top(id) {
                queue.push(id.as_str());
            }
        } else if let Some(&(strength, parent)) = found.parents(id).first()
            && accept_link(id, strength)
        {
            kids.entry(parent).or_default().push(id);
        }
    }
    let mut anchored: HashSet<&str> = queue.iter().copied().collect();
    while let Some(id) = queue.pop() {
        for &kid in kids.get(id).into_iter().flatten() {
            if anchored.insert(kid) {
                queue.push(kid);
            }
        }
    }
    anchored
}

/// Numbers the groups that the strongest links form among `rest`.
fn parts<'e>(found: &'e Evidence, rest: &[&'e str]) -> HashMap<&'e str, usize> {
    let members: HashSet<&str> = rest.iter().copied().collect();
    let mut beside: HashMap<&str, Vec<&str>> = HashMap::new();
    for &id in rest {
        if let Some(&(_, parent)) = found.parents(id).first()
            && members.contains(parent)
        {
            beside.entry(id).or_default().push(parent);
            beside.entry(parent).or_default().push(id);
        }
    }
    let mut parts = HashMap::new();
    for (part, &start) in rest.iter().enumerate() {
        if parts.contains_key(start) {
            continue;
        }
        parts.insert(start, part);
        let mut queue = vec![start];
        while let Some(id) = queue.pop() {
            for &next in beside.get(id).into_iter().flatten() {
                if !parts.contains_key(next) {
                    parts.insert(next, part);
                    queue.push(next);
                }
            }
        }
    }
    parts
}
