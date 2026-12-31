// SPDX-License-Identifier: AGPL-3.0-only
//! A capped read places each thread as a full read does, or calls it or its top ambiguous.

use super::*;
use crate::import::t3::tests::add_threads;

const CASES: u64 = 250;
const NO_CHILD_INDEX: &str = "DROP INDEX orchestration_v2_projection_subagents_child_thread_idx;";
const CLEAR: &str = "DELETE FROM orchestration_v2_projection_threads; DELETE FROM projection_threads;
    DELETE FROM orchestration_v2_projection_messages; DELETE FROM orchestration_v2_projection_subagents;";

/// A small generator with a fixed seed, so a failure names a case that can be run again.
struct Dice(u64);

impl Dice {
    fn below(&mut self, sides: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % sides
    }

    fn pick<'a>(&mut self, from: &'a [String]) -> &'a str {
        &from[self.below(from.len())]
    }
}

/// Fills both databases with one random graph and returns its thread ids.
fn seed(dice: &mut Dice, main: &Connection, fork: &Connection) -> Vec<String> {
    main.execute_batch(CLEAR).unwrap();
    fork.execute_batch("DELETE FROM fork_orch_members;")
        .unwrap();
    let count = 3 + dice.below(6);
    let ids: Vec<String> = (0..count)
        .map(|at| {
            let start = if dice.below(6) == 0 {
                "thread:delegated-task:"
            } else {
                ""
            };
            format!("{start}t{at}")
        })
        .collect();
    let mut named = ids.clone();
    named.push("gone".to_owned());
    for id in &ids {
        match dice.below(8) {
            0 => v1(main, id),
            1 => message(main, id),
            _ => {
                let relation = ["", "", "fork", "subagent", "subagent", "subagent"][dice.below(6)];
                let is_bare = relation.is_empty() && dice.below(3) > 0;
                let parent = (dice.below(3) > 0 && !is_bare).then(|| dice.pick(&named));
                let root = if dice.below(3) > 0 && !is_bare {
                    dice.pick(&named)
                } else {
                    ""
                };
                let side = if dice.below(5) == 0 {
                    ",\"sideChat\":true"
                } else {
                    ""
                };
                let at = dice.below(4).to_string();
                add_threads(main, &[(id, &at, &lineage(root, parent, relation, side))]);
                if dice.below(6) == 0 {
                    main.execute(
                        "UPDATE orchestration_v2_projection_threads SET archived_at = '1' WHERE thread_id = ?1",
                        [id],
                    )
                    .unwrap();
                }
            }
        }
        if dice.below(3) == 0 {
            let (parent, root) = (dice.pick(&named), dice.pick(&named));
            member(fork, id, parent, root, None);
        }
        for row in 0..dice.below(6).saturating_sub(3) {
            let started = dice.below(3).to_string();
            let key = format!("{}-{id}-{row}", dice.below(10));
            sub(main, &key, dice.pick(&named), id, Some(&started));
        }
    }
    ids
}

fn family(main: &Connection, fork: &Connection, caps: Caps) -> Family {
    let schema = Schema::load(main).unwrap();
    let reader = Reader::new(main);
    let beside = Reader::beside(fork, &reader);
    let fork = Fork {
        reader: &beside,
        shape: ForkShape {
            member_links: true,
            ..ForkShape::default()
        },
    };
    Family::read_within(&reader, &schema, Some(&fork), caps)
}

/// Whether `id` is a child, its top and its parent.
fn place_of<'f>(family: &'f Family, id: &str) -> (bool, Option<&'f str>, Option<&'f str>) {
    let owner = family.owner_of(id);
    let mut kin = owner.map_or(&[][..], |top| family.children_of(top)).iter();
    let kin = kin.find(|kin| kin.id == id);
    (
        family.is_child(id),
        owner,
        kin.map(|kin| kin.parent.as_str()),
    )
}

#[test]
fn a_capped_read_agrees_with_a_full_read_or_says_that_it_cannot_tell() {
    for damage in ["", NO_CHILD_INDEX] {
        let (main, fork) = (umcode_db(&[]), fork_db(""));
        main.execute_batch(damage).unwrap();
        let (mut all, mut decided) = (0, 0);
        for case in 0..CASES {
            let mut dice = Dice(case * 7_919 + 1);
            let ids = seed(&mut dice, &main, &fork);
            let full = family(&main, &fork, Caps::DEFAULT);
            assert!(full.is_complete(), "case {case}");
            let caps = Caps {
                threads: 1 + dice.below(12),
                members: 1 + dice.below(6),
                subs: 1 + dice.below(6),
                page: 1 + dice.below(3),
                candidates: if dice.below(4) == 0 {
                    0
                } else {
                    Caps::DEFAULT.candidates
                },
            };
            let capped = family(&main, &fork, caps);
            for id in &ids {
                all += 1;
                let place = place_of(&capped, id);
                if capped.is_ambiguous(id) || place.1.is_some_and(|top| capped.is_ambiguous(top)) {
                    continue;
                }
                decided += 1;
                assert_eq!(place, place_of(&full, id), "case {case}: {id} {damage}");
            }
        }
        assert!(
            decided * 4 > all,
            "only {decided} of {all} were decided {damage}"
        );
    }
}
