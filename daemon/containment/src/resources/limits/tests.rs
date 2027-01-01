use super::*;

const GIB: u64 = 1 << 30;
const POOL: u64 = 54 * GIB;

fn wish(max: u64) -> ProjectLimit {
    ProjectLimit {
        max_bytes: Some(max * GIB),
        high_bytes: None,
    }
}

fn wishes(list: &[(&str, u64)]) -> BTreeMap<String, ProjectLimit> {
    list.iter()
        .map(|(project, max)| ((*project).to_owned(), wish(*max)))
        .collect()
}

fn idle(home: Home) -> SeenProject {
    SeenProject {
        home,
        own: SliceUsage::default(),
        child: SliceUsage::default(),
        movable: true,
    }
}

fn slice<'a>(seen: &'a mut Observed, slice: &Slice) -> &'a mut SliceUsage {
    match slice {
        Slice::Shared => &mut seen.shared,
        Slice::Own(project) => &mut seen.projects.get_mut(project).unwrap().own,
        Slice::Child(project) => &mut seen.projects.get_mut(project).unwrap().child,
    }
}

/// Does what the keeper does with a step; usage falls to `below` in a `Wait`.
fn act(seen: &mut Observed, step: &Step) {
    match step.clone() {
        Step::Soften {
            slice: at, high, ..
        } => slice(seen, &at).high = Some(high),
        Step::Wait {
            slice: at, below, ..
        } => slice(seen, &at).current = below,
        Step::Harden {
            slice: at,
            target,
            below,
        } => {
            let now = slice(seen, &at);
            assert!(
                now.current <= below,
                "written although {} are in use",
                now.current
            );
            assert_eq!(below, target - margin(target));
            now.max = Some(target);
        }
        Step::Set {
            slice: at,
            max,
            high,
        } => {
            let now = slice(seen, &at);
            assert!(
                max.is_none_or(|max| now.max.is_some_and(|old| old <= max) || now.current == 0),
                "a decrease of a used slice skipped its phases: {step:?}"
            );
            now.max = max;
            now.high = high;
        }
        Step::Move { project, to } => {
            let now = seen.projects.get_mut(&project).unwrap();
            assert!(now.movable, "M1: {project} moved while it runs");
            now.home = to;
        }
    }
}

fn settle(seen: &mut Observed, wishes: &BTreeMap<String, ProjectLimit>) -> Vec<Step> {
    let mut steps = Vec::new();
    while let Some(step) = next_step(POOL, wishes, seen) {
        act(seen, &step);
        assert!(fits(POOL, seen), "M2 after {step:?}: {seen:?}");
        steps.push(step);
        assert!(steps.len() < 200, "no end: {steps:?}");
    }
    steps
}

fn one(home: Home) -> Observed {
    Observed {
        projects: BTreeMap::from([("p".to_owned(), idle(home))]),
        ..Observed::default()
    }
}

/// A project in its own slice with `max` GiB, and the shared rest.
fn applied(max: u64) -> Observed {
    let mut seen = one(Home::Own);
    let now = seen.projects.get_mut("p").unwrap();
    now.own.max = Some(max * GIB);
    now.own.current = GIB;
    now.movable = false;
    seen.shared.max = Some(POOL - max * GIB);
    seen.shared.current = GIB;
    seen
}

fn position(steps: &[Step], wanted: impl Fn(&Step) -> bool) -> usize {
    steps
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("step not found in {steps:?}"))
}

#[test]
fn m5_nothing_happens_without_a_limit() {
    let mut seen = one(Home::Shared);
    assert_eq!(settle(&mut seen, &BTreeMap::new()), []);
}

#[test]
fn a_new_limit_caps_running_agents_and_applies_once_they_stopped() {
    let wishes = wishes(&[("p", 26)]);
    let mut seen = one(Home::Shared);
    let now = seen.projects.get_mut("p").unwrap();
    now.movable = false;
    now.child.current = 30 * GIB;
    let steps = settle(&mut seen, &wishes);
    let child = Slice::Child("p".to_owned());
    let below = 26 * GIB - margin(26 * GIB);
    assert_eq!(
        steps,
        [
            Step::Soften {
                slice: child.clone(),
                target: 26 * GIB,
                high: below
            },
            Step::Wait {
                slice: child.clone(),
                target: 26 * GIB,
                below
            },
            Step::Harden {
                slice: child.clone(),
                target: 26 * GIB,
                below
            },
            Step::Set {
                slice: child,
                max: Some(26 * GIB),
                high: None
            },
        ]
    );
    assert_eq!(seen.shared.max, None, "nobody pays before the home changes");

    seen.projects.get_mut("p").unwrap().movable = true;
    let steps = settle(&mut seen, &wishes);
    let shared = position(&steps, |step| {
        matches!(
            step,
            Step::Harden {
                slice: Slice::Shared,
                ..
            }
        )
    });
    let own = position(&steps, |step| {
        matches!(
            step,
            Step::Set {
                slice: Slice::Own(_),
                ..
            }
        )
    });
    let moved = position(&steps, |step| {
        matches!(step, Step::Move { to: Home::Own, .. })
    });
    assert!(shared < own && own < moved, "{steps:?}");
    assert_eq!(seen.shared.max, Some(28 * GIB));
    assert_eq!(seen.shared.high, None);
    assert_eq!(seen.projects["p"].own.max, Some(26 * GIB));
}

#[test]
fn a_lower_limit_is_set_in_place_before_the_shared_one_grows() {
    let mut seen = applied(26);
    let steps = settle(&mut seen, &wishes(&[("p", 20)]));
    let own = position(&steps, |step| {
        matches!(
            step,
            Step::Harden {
                slice: Slice::Own(_),
                ..
            }
        )
    });
    let shared = position(&steps, |step| {
        matches!(
            step,
            Step::Set {
                slice: Slice::Shared,
                ..
            }
        )
    });
    assert!(own < shared, "{steps:?}");
    assert_eq!(seen.projects["p"].own.max, Some(20 * GIB));
    assert_eq!(seen.shared.max, Some(34 * GIB));
}

#[test]
fn a_higher_limit_waits_for_the_shared_one_to_shrink() {
    let mut seen = applied(26);
    let steps = settle(&mut seen, &wishes(&[("p", 30)]));
    let shared = position(&steps, |step| {
        matches!(
            step,
            Step::Harden {
                slice: Slice::Shared,
                ..
            }
        )
    });
    let own = position(&steps, |step| {
        matches!(
            step,
            Step::Set {
                slice: Slice::Own(_),
                ..
            }
        )
    });
    assert!(shared < own, "{steps:?}");
    assert_eq!(seen.projects["p"].own.max, Some(30 * GIB));
    assert_eq!(seen.shared.max, Some(24 * GIB));
}

#[test]
fn a_cleared_limit_stays_until_the_slice_is_empty() {
    let mut seen = applied(26);
    let before = seen.clone();
    assert_eq!(settle(&mut seen, &BTreeMap::new()), []);
    assert_eq!(seen, before);
    seen.projects.get_mut("p").unwrap().movable = true;
    let steps = settle(&mut seen, &BTreeMap::new());
    assert!(
        matches!(
            &steps[0],
            Step::Move {
                to: Home::Shared,
                ..
            }
        ),
        "{steps:?}"
    );
    assert_eq!(seen.shared.max, None);
    assert_eq!(seen.projects["p"].own.max, None);
}

#[test]
fn a_held_decrease_blocks_only_what_it_pays_for() {
    let mut seen = applied(26);
    seen.projects.insert("q".to_owned(), idle(Home::Shared));
    seen.held.insert(Slice::Own("p".to_owned()));
    let wishes = wishes(&[("p", 10), ("q", 40)]);
    settle(&mut seen, &wishes);
    assert_eq!(seen.projects["p"].own.max, Some(26 * GIB));
    assert_eq!(
        seen.projects["q"].home,
        Home::Shared,
        "28 GiB do not hold 40"
    );
    seen.held.clear();
    settle(&mut seen, &wishes);
    assert_eq!(seen.projects["q"].own.max, Some(40 * GIB));
    assert_eq!(seen.shared.max, Some(4 * GIB));
}

#[test]
fn a_restart_in_any_phase_continues_from_the_real_values() {
    let wishes = wishes(&[("p", 20)]);
    let mut whole = applied(26);
    whole.projects.get_mut("p").unwrap().own.current = 25 * GIB;
    let steps = settle(&mut whole.clone(), &wishes);
    for cut in 0..steps.len() {
        let mut seen = whole.clone();
        for step in &steps[..cut] {
            act(&mut seen, step);
        }
        settle(&mut seen, &wishes);
        assert_eq!(seen.projects["p"].own.max, Some(20 * GIB), "cut at {cut}");
        assert_eq!(seen.projects["p"].own.high, None, "cut at {cut}");
        assert_eq!(seen.shared.max, Some(34 * GIB), "cut at {cut}");
    }
}

/// xorshift: the same run every time, and the seed is in every message.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

/// T11: wishes, launches and ends arrive between any two steps; M1 and M2 hold after each, and it ends.
#[test]
fn t11_random_changes_over_five_projects_keep_the_rules_and_end() {
    const PROJECTS: [&str; 5] = ["a", "b", "c", "d", "e"];
    for seed in 1_u64..=300 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut seen = Observed::default();
        for project in PROJECTS {
            seen.projects.insert(project.to_owned(), idle(Home::Shared));
        }
        let mut wishes: BTreeMap<String, ProjectLimit> = BTreeMap::new();
        for _ in 0..120 {
            let project = PROJECTS[dice.roll(5) as usize].to_owned();
            match dice.roll(8) {
                0 => {
                    wishes.remove(&project);
                }
                1 => {
                    let max = (1 + dice.roll(30)) * GIB;
                    let high = (dice.roll(3) == 0).then_some(max / 2);
                    let wish = ProjectLimit {
                        max_bytes: Some(max),
                        high_bytes: high,
                    };
                    if check_wish(POOL, &project, wish, &wishes).is_ok() {
                        wishes.insert(project, wish);
                    }
                }
                2 => {
                    let now = seen.projects.get_mut(&project).unwrap();
                    now.movable = !now.movable;
                    let used = if now.movable { 0 } else { dice.roll(8) * GIB };
                    match now.home {
                        Home::Own => now.own.current = used.min(now.own.max.unwrap_or(used)),
                        Home::Shared => now.child.current = used.min(now.child.max.unwrap_or(used)),
                    }
                }
                _ => {
                    if let Some(step) = next_step(POOL, &wishes, &seen) {
                        act(&mut seen, &step);
                        assert!(
                            fits(POOL, &seen),
                            "seed {seed}, M2 after {step:?}: {seen:?}"
                        );
                    }
                }
            }
        }
        for now in seen.projects.values_mut() {
            now.movable = true;
            now.own.current = 0;
            now.child.current = 0;
        }
        settle(&mut seen, &wishes);
        for project in PROJECTS {
            let (now, wish) = (&seen.projects[project], wish_of(&wishes, project));
            assert!(
                holds(&now.own, wish),
                "seed {seed}, {project}: {now:?}, {wish:?}"
            );
            let home = if wish.max_bytes.is_some() {
                Home::Own
            } else {
                Home::Shared
            };
            assert_eq!(now.home, home, "seed {seed}, {project}");
        }
    }
}

#[test]
fn check_wish_names_the_numbers() {
    let others = wishes(&[("p", 50), ("q", 30)]);
    let refused = |wish| check_wish(POOL, "p", wish, &others).unwrap_err();
    assert_eq!(
        check_wish(POOL, "p", wish(20), &others),
        Ok(()),
        "its own old limit does not count"
    );
    assert_eq!(
        check_wish(POOL, "p", ProjectLimit::default(), &others),
        Ok(())
    );
    let sum = refused(wish(21));
    for number in ["21 GB", "54 GB", "30 GB", "4 GB", "At most 20 GB"] {
        assert!(sum.contains(number), "{number} is missing: {sum}");
    }
    let small = refused(ProjectLimit {
        max_bytes: Some(512 << 20),
        high_bytes: None,
    });
    assert!(
        small.contains("1 GB") && small.contains("512 MB"),
        "{small}"
    );
    let above = refused(ProjectLimit {
        max_bytes: Some(8 * GIB),
        high_bytes: Some(9 * GIB),
    });
    assert!(above.contains("9 GB") && above.contains("8 GB"), "{above}");
    let alone = refused(ProjectLimit {
        max_bytes: None,
        high_bytes: Some(9 * GIB),
    });
    assert!(alone.contains("9 GB"), "{alone}");
}
