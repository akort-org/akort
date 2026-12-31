// SPDX-License-Identifier: AGPL-3.0-only
//! Picks one parent and one top-level thread for each child, whatever the order of the rows.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};

use super::Kin;
use super::evidence::{Evidence, ROOTS};

pub(super) struct Placed {
    pub owners: HashMap<String, Option<String>>,
    /// The descendants of each top that has any, parents first.
    pub kin: HashMap<String, Vec<Kin>>,
    /// Parents that rows name for a child in the tree of another top, each once per child.
    pub foreign_links: usize,
    /// The children that no parent evidence places, so that only the root of a thread below can.
    pub adrift: HashSet<String>,
}

/// A way out of a cycle, best first: strength, member, its place among equals, new parent.
type Exit<'e> = (u8, &'e str, usize, &'e str);

/// The number of its cycle for each thread on one.
type Cycles<'e> = HashMap<&'e str, usize>;

type Kids<'e> = HashMap<&'e str, Vec<&'e str>>;

struct Placer<'e> {
    evidence: &'e Evidence,
    children: Vec<&'e str>,
    parents: HashMap<&'e str, &'e str>,
    owners: HashMap<&'e str, &'e str>,
    /// Exits whose new parent is not placed yet, by that parent.
    waiting: HashMap<&'e str, Vec<Exit<'e>>>,
    ready: BinaryHeap<Reverse<Exit<'e>>>,
    adrift: HashSet<String>,
}

pub(super) fn place(evidence: &Evidence) -> Placed {
    let ids = evidence.threads.keys().map(String::as_str);
    let mut children: Vec<&str> = ids.filter(|id| evidence.is_child(id)).collect();
    children.sort_unstable();
    let parents = children.iter().filter_map(|&id| {
        let (_, parent) = evidence.parents(id).into_iter().next()?;
        Some((id, parent))
    });
    let mut placer = Placer {
        evidence,
        parents: parents.collect(),
        children,
        owners: HashMap::new(),
        waiting: HashMap::new(),
        ready: BinaryHeap::new(),
        adrift: HashSet::new(),
    };
    let kids = placer.kids();
    let tops: Vec<&str> = kids.keys().copied().collect();
    for top in tops {
        if !evidence.is_child(top) {
            placer.flood(&kids, top, top);
        }
    }
    let cycles = placer.cycles();
    placer.find_exits(&cycles);
    placer.take_exits(&kids);
    let children = placer.children.iter();
    let adrift = children.filter(|id| !placer.owners.contains_key(**id));
    placer.adrift = adrift.map(|id| (*id).to_owned()).collect();
    placer.rescue(&kids, &cycles);
    placer.finish()
}

impl<'e> Placer<'e> {
    /// The children of each parent, in id order.
    fn kids(&self) -> Kids<'e> {
        let mut kids = Kids::new();
        for &child in &self.children {
            if let Some(&parent) = self.parents.get(child) {
                kids.entry(parent).or_default().push(child);
            }
        }
        kids
    }

    /// Gives every thread below `start` that has no owner yet to `owner`.
    fn flood(&mut self, kids: &Kids<'e>, start: &'e str, owner: &'e str) {
        let mut stack = vec![start];
        while let Some(id) = stack.pop() {
            let exits = self.waiting.remove(id).into_iter().flatten();
            self.ready.extend(exits.map(Reverse));
            for &kid in kids.get(id).into_iter().flatten() {
                if !self.owners.contains_key(kid) {
                    self.owners.insert(kid, owner);
                    stack.push(kid);
                }
            }
        }
    }

    /// Collects the evidence of each cycle member for a parent outside its cycle.
    fn find_exits(&mut self, cycles: &Cycles<'e>) {
        let mut members: Vec<(&str, usize)> = cycles.iter().map(|(id, at)| (*id, *at)).collect();
        members.sort_unstable();
        for (member, cycle) in members {
            for (at, (strength, parent)) in self.evidence.parents(member).into_iter().enumerate() {
                if cycles.get(parent) == Some(&cycle) {
                    continue;
                }
                let exit = (strength, member, at, parent);
                if self.owners.contains_key(parent) || !self.evidence.is_child(parent) {
                    self.ready.push(Reverse(exit));
                } else {
                    self.waiting.entry(parent).or_default().push(exit);
                }
            }
        }
    }

    fn cycles(&self) -> Cycles<'e> {
        let mut walked: HashMap<&str, usize> = HashMap::new();
        let mut cycles = Cycles::new();
        for (walk, &start) in self.children.iter().enumerate() {
            if self.owners.contains_key(start) {
                continue;
            }
            let mut next = Some(start);
            while let Some(id) = next {
                if let Some(&earlier) = walked.get(id) {
                    if earlier == walk {
                        let mut member = id;
                        while cycles.insert(member, walk).is_none() {
                            member = self.parents[member];
                        }
                    }
                    break;
                }
                walked.insert(id, walk);
                next = self.parents.get(id).copied();
            }
        }
        cycles
    }

    /// Takes the best exit to a placed parent first; each one places a whole cycle and all below it.
    fn take_exits(&mut self, kids: &Kids<'e>) {
        while let Some(Reverse((_, member, _, parent))) = self.ready.pop() {
            if self.owners.contains_key(member) {
                continue;
            }
            let owner = self.owners.get(parent).copied().unwrap_or(parent);
            self.attach(kids, member, parent, owner);
        }
    }

    fn attach(&mut self, kids: &Kids<'e>, id: &'e str, parent: &'e str, owner: &'e str) {
        self.parents.insert(id, parent);
        self.owners.insert(id, owner);
        self.flood(kids, id, owner);
    }

    /// Places what is left by the root that any thread in it names, parentless chains before cycles.
    fn rescue(&mut self, kids: &Kids<'e>, cycles: &Cycles<'e>) {
        let mut heads: Vec<Vec<&'e str>> = Vec::new();
        for &child in &self.children {
            if !self.parents.contains_key(child) {
                heads.push(vec![child]);
            }
        }
        let mut rings: BTreeMap<usize, Vec<&'e str>> = BTreeMap::new();
        for &child in &self.children {
            if let Some(&cycle) = cycles.get(child) {
                rings.entry(cycle).or_default().push(child);
            }
        }
        heads.extend(rings.into_values());
        for heads in heads {
            if self.owners.contains_key(heads[0]) {
                continue;
            }
            if let Some((head, top)) = self.nearest_root(kids, &heads) {
                self.attach(kids, head, top, top);
                self.take_exits(kids);
            }
        }
    }

    /// The top named nearest to `heads`, by the smallest id among equals, and the head above that thread.
    fn nearest_root(&self, kids: &Kids<'e>, heads: &[&'e str]) -> Option<(&'e str, &'e str)> {
        let mut seen: HashSet<&str> = heads.iter().copied().collect();
        let mut level: Vec<(&str, &str)> = heads.iter().map(|&head| (head, head)).collect();
        while !level.is_empty() {
            level.sort_unstable();
            for &(id, head) in &level {
                if let Some(top) = self.evidence.named_top(id) {
                    return Some((head, top));
                }
            }
            let mut below = Vec::new();
            for (id, head) in level {
                for &kid in kids.get(id).into_iter().flatten() {
                    if seen.insert(kid) {
                        below.push((kid, head));
                    }
                }
            }
            level = below;
        }
        None
    }

    /// A root is no such link: that of a fork's agent is the root of the fork.
    fn foreign_links(&self) -> usize {
        let foreign = self.children.iter().map(|&child| {
            let owner = self.owners.get(child);
            let Some(&owner) = owner.filter(|_| !self.evidence.ambiguous.contains(child)) else {
                return 0;
            };
            let named = self.evidence.parents(child).into_iter();
            let named = named.filter(|(strength, _)| *strength < ROOTS);
            let elsewhere = named.filter(|(_, parent)| match self.owners.get(parent) {
                Some(&other) => other != owner,
                None => !self.evidence.is_child(parent) && *parent != owner,
            });
            let parents: HashSet<&str> = elsewhere.map(|(_, parent)| parent).collect();
            parents.len()
        });
        foreign.sum()
    }

    fn finish(self) -> Placed {
        let kids = self.kids();
        let evidence = self.evidence;
        let mut placed = Placed {
            owners: HashMap::with_capacity(self.children.len()),
            kin: HashMap::new(),
            foreign_links: self.foreign_links(),
            adrift: self.adrift,
        };
        for &child in &self.children {
            let owner = self.owners.get(child).map(|&owner| owner.to_owned());
            placed.owners.insert(child.to_owned(), owner);
        }
        for &top in kids.keys().filter(|top| !evidence.is_child(top)) {
            let mut kin = Vec::new();
            let mut queue = VecDeque::from([top]);
            while let Some(parent) = queue.pop_front() {
                for &id in kids.get(parent).into_iter().flatten() {
                    kin.push(evidence.kin(id, parent));
                    queue.push_back(id);
                }
            }
            placed.kin.insert(top.to_owned(), kin);
        }
        placed
    }
}
