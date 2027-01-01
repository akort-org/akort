// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, RawThread};
use super::super::raw::{Relation, SourceStatus};
use super::{Forest, ForestCounts, MAX_DEPTH, allocate, build, cap};
use crate::import::umcode::AgentSlot;

fn thread(id: &str, parent: Option<&str>, relation: Relation) -> RawThread {
    RawThread {
        id: id.into(),
        title: String::new(),
        parent: parent.map(Into::into),
        relation,
        deleted: false,
        updated_at: "2026-01-01".into(),
        provider_thread: None,
        worktree: None,
        model: None,
        instance: None,
        has_pr_links: false,
    }
}

fn agent(id: &str, parent: &str) -> RawThread {
    thread(id, Some(parent), Relation::Subagent)
}

fn deleted(mut row: RawThread) -> RawThread {
    row.deleted = true;
    row
}

fn sub(id: &str, parent: &str, child: Option<&str>, status: SourceStatus) -> RawSub {
    RawSub {
        id: id.into(),
        parent_thread: parent.into(),
        child_thread: child.map(Into::into),
        status,
        started_at: None,
        updated_at: "2026-01-01".into(),
    }
}

fn group(threads: Vec<RawThread>, subs: Vec<RawSub>) -> RawGroup {
    RawGroup {
        threads,
        subs,
        unread: false,
    }
}

fn root_with(agents: Vec<RawThread>) -> RawGroup {
    let subs = agents
        .iter()
        .filter(|row| row.relation == Relation::Subagent)
        .map(|row| {
            sub(
                &format!("sub-{}", row.id),
                row.parent.as_deref().unwrap_or("R"),
                Some(&row.id),
                SourceStatus::Running,
            )
        })
        .collect();
    group(agents, subs)
}

fn name(group: &RawGroup, source: AgentSource) -> String {
    match source {
        AgentSource::Thread { thread, .. } => group.threads[thread].id.clone(),
        AgentSource::SubOnly { sub } => format!("sub:{}", group.subs[sub].id),
    }
}

/// `child<parent` in output order; checks that parents come first and no row repeats.
fn shape(group: &RawGroup, agents: &[KeptAgent]) -> Vec<String> {
    let mut names = Vec::new();
    let mut out = Vec::new();
    for (index, agent) in agents.iter().enumerate() {
        let parent = match agent.parent {
            AgentSlot::Root => "-",
            AgentSlot::Child(above) => {
                assert!(above < index, "parent {above} is not before {index}");
                names[above]
            }
        };
        let own: &str = Box::leak(name(group, agent.source).into_boxed_str());
        assert!(!names.contains(&own), "{own} appears twice");
        out.push(format!("{own}<{parent}"));
        names.push(own);
    }
    out
}

fn depth(agents: &[KeptAgent]) -> usize {
    let mut depths: Vec<usize> = Vec::new();
    for agent in agents {
        depths.push(match agent.parent {
            AgentSlot::Root => 1,
            AgentSlot::Child(above) => depths[above] + 1,
        });
    }
    depths.into_iter().max().unwrap_or(0)
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % limit
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            items.swap(index, self.below(index + 1));
        }
    }

    /// The tree of `R` with side chat `S` below `a0`, deleted agents and leaves.
    fn group(&mut self) -> RawGroup {
        let size = 1 + self.below(30);
        let mut threads = vec![thread("S", Some("a0"), Relation::SideChat)];
        let mut subs = Vec::new();
        for index in 0..size {
            let parent = match self.below(12) {
                _ if index == 0 => "R".to_owned(),
                0 => "R".to_owned(),
                1 | 2 => "S".to_owned(),
                _ => format!("a{}", self.below(index)),
            };
            let mut row = agent(&format!("a{index}"), &parent);
            row.deleted = self.below(6) == 0;
            row.updated_at = format!("2026-01-0{}", 1 + self.below(4));
            for copy in 0..self.below(3) {
                let status = [SourceStatus::Running, SourceStatus::Completed][self.below(2)];
                let mut link = sub(&format!("l{index}-{copy}"), &parent, Some(&row.id), status);
                link.started_at = Some(format!("2026-01-0{}", 1 + self.below(3)));
                subs.push(link);
            }
            if self.below(4) == 0 {
                let status = SourceStatus::Waiting;
                subs.push(sub(&format!("leaf{index}"), &row.id, None, status));
            }
            threads.push(row);
        }
        group(threads, subs)
    }
}

#[test]
fn agents_below_side_chats_move_to_the_nearest_agent_above_them() {
    let mut group = root_with(vec![
        agent("a", "R"),
        agent("b", "a"),
        thread("S", Some("a"), Relation::SideChat),
        agent("s1", "S"),
        agent("s2", "s1"),
        thread("T", Some("S"), Relation::SideChat),
        deleted(agent("gone", "T")),
        agent("t1", "gone"),
        thread("U", Some("R"), Relation::SideChat),
        agent("u1", "U"),
    ]);
    group
        .subs
        .push(sub("leaf", "S", None, SourceStatus::Running));
    let root = build("R", &group);
    assert_eq!(
        shape(&group, &root.agents),
        ["a<-", "u1<-", "b<a", "sub:leaf<a", "s1<a", "s2<s1", "t1<a"]
    );
    let expected = ForestCounts {
        deleted: 1,
        from_side_chats: 4,
        ..ForestCounts::default()
    };
    assert_eq!(root.counts, expected);
}

#[test]
fn rows_that_do_not_lead_to_the_root_are_counted_and_end_the_walk() {
    let group = root_with(vec![
        agent("a", "R"),
        agent("lost", "gone"),
        agent("lost-child", "lost"),
        thread("nobody", None, Relation::Subagent),
        agent("x", "y"),
        agent("y", "z"),
        agent("z", "x"),
        agent("self", "self"),
        deleted(agent("old", "gone")),
    ]);
    let root = build("R", &group);
    assert_eq!(shape(&group, &root.agents), ["a<-"]);
    assert_eq!((root.found(), root.counts.unreached), (1, 7));
}

#[test]
fn children_of_deleted_rows_take_the_nearest_living_ancestor() {
    let group = root_with(vec![
        agent("a", "R"),
        deleted(agent("b", "a")),
        deleted(agent("c", "b")),
        agent("d", "c"),
        deleted(agent("e", "R")),
        agent("f", "e"),
    ]);
    let forest = build("R", &group);
    assert_eq!(shape(&group, &forest.agents), ["a<-", "f<-", "d<a"]);
    assert_eq!(forest.counts.deleted, 3);
}

#[test]
fn the_latest_started_subagent_row_wins() {
    use SourceStatus::{Completed, Failed, Running};
    let mut old = sub("s3", "R", Some("a"), Failed);
    old.started_at = Some("2026-01-01".into());
    old.updated_at = "2026-09-09".into();
    let mut tied = sub("s1", "R", Some("a"), Completed);
    tied.started_at = Some("2026-02-01".into());
    let mut latest = sub("s2", "R", Some("a"), Running);
    latest.updated_at = "2026-02-01".into();
    let mut group = root_with(vec![agent("a", "R")]);
    group.subs = vec![latest, old, tied];
    for _ in 0..3 {
        group.subs.rotate_left(1);
        let forest = build("R", &group);
        let [kept] = forest.agents.as_slice() else {
            panic!("one agent expected")
        };
        let AgentSource::Thread { sub: Some(sub), .. } = kept.source else {
            panic!("a linked thread expected")
        };
        assert_eq!(group.subs[sub].id, "s2");
        assert_eq!(forest.counts.duplicate_subs, 2);
    }
}

#[test]
fn rows_without_a_child_thread_become_leaves() {
    let live = SourceStatus::Running;
    let mut group = root_with(vec![agent("a", "R")]);
    group.subs.extend([
        sub("inner", "a", None, live),
        sub("a", "R", None, live),
        sub("unread", "a", Some("not-read"), live),
    ]);
    let forest = build("R", &group);
    assert_eq!(
        shape(&group, &forest.agents),
        ["sub:a<-", "a<-", "sub:inner<a", "sub:unread<a"]
    );
    let expected = ForestCounts {
        missing_children: 1,
        ..ForestCounts::default()
    };
    assert_eq!(forest.counts, expected);
}

#[test]
fn a_row_read_twice_appears_once() {
    let mut group = root_with(vec![agent("a", "R"), agent("b", "a"), agent("a", "R")]);
    let leaf = sub("s", "a", None, SourceStatus::Running);
    group.subs.extend([leaf.clone(), leaf]);
    let forest = build("R", &group);
    assert_eq!(shape(&group, &forest.agents), ["a<-", "b<a", "sub:s<a"]);
}

#[test]
fn deep_agents_hang_on_their_depth_seven_ancestor() {
    let rows = (1..=12).map(|n| agent(&format!("d{n:02}"), &format!("d{:02}", n - 1)));
    let mut group = root_with(rows.collect());
    group.threads[0].parent = Some("R".into());
    let forest = build("R", &group);
    let shape = shape(&group, &forest.agents);
    assert_eq!(
        shape[7..],
        ["d08<d07", "d09<d07", "d10<d07", "d11<d07", "d12<d07"]
    );
    assert_eq!(forest.counts.flattened, 4);
}

#[test]
fn cap_keeps_live_agents_with_their_ancestors_first() {
    let mut group = root_with(vec![
        agent("deep", "mid"),
        agent("mid", "old"),
        agent("old", "R"),
        agent("new", "R"),
        agent("newer", "R"),
    ]);
    group.threads[0].updated_at = "2026-04-01".into();
    group.threads[3].updated_at = "2026-02-01".into();
    group.threads[4].updated_at = "2026-03-01".into();
    let forest = build("R", &group);
    let kept = |limit| shape(&group, &cap(&forest, limit));
    assert!(kept(0).is_empty());
    assert_eq!(kept(1), ["newer<-"]);
    assert_eq!(kept(2), ["new<-", "newer<-"]);
    assert_eq!(kept(3), ["old<-", "mid<old", "deep<mid"]);
    assert_eq!(kept(4), ["newer<-", "old<-", "mid<old", "deep<mid"]);
    assert_eq!(cap(&forest, 5), forest.agents);
    assert_eq!(cap(&forest, usize::MAX), forest.agents);
}

#[test]
fn settled_subagents_are_skipped_and_counted() {
    use SourceStatus::{
        Cancelled, Completed, Failed, Idle, Interrupted, Pending, Unknown, Waiting,
    };
    let settled_statuses = [Completed, Failed, Cancelled, Interrupted, Idle, Unknown];
    let mut threads = vec![
        agent("live-p", "R"),
        agent("live-w", "R"),
        agent("no-sub", "R"),
    ];
    let mut subs = vec![
        sub("sp", "R", Some("live-p"), Pending),
        sub("sw", "R", Some("live-w"), Waiting),
        sub("leaf-live", "R", None, Waiting),
        sub("leaf-done", "R", None, Completed),
    ];
    for (idx, status) in settled_statuses.into_iter().enumerate() {
        let id = format!("done-{idx}");
        threads.push(agent(&id, "R"));
        subs.push(sub(&format!("sd-{idx}"), "R", Some(&id), status));
    }
    let group = group(threads, subs);
    let forest = build("R", &group);
    assert_eq!(
        shape(&group, &forest.agents),
        ["sub:leaf-live<-", "live-p<-", "live-w<-"]
    );
    assert_eq!(
        forest.counts,
        ForestCounts {
            settled: 8,
            ..ForestCounts::default()
        }
    );
}

#[test]
fn live_descendant_under_settled_parent_is_promoted() {
    use SourceStatus::{Completed, Running};
    let group = group(
        vec![
            agent("s1", "R"),
            agent("s2", "s1"),
            agent("live-under-root", "s2"),
            agent("live-parent", "R"),
            agent("s3", "live-parent"),
            agent("live-grandchild", "s3"),
            thread("S", Some("live-parent"), Relation::SideChat),
            agent("s4", "S"),
            agent("live-after-side", "s4"),
        ],
        vec![
            sub("r1", "R", Some("s1"), Completed),
            sub("r2", "s1", Some("s2"), Completed),
            sub("r3", "s2", Some("live-under-root"), Running),
            sub("r4", "R", Some("live-parent"), Running),
            sub("r5", "live-parent", Some("s3"), Completed),
            sub("r6", "s3", Some("live-grandchild"), Running),
            sub("r7", "S", Some("s4"), Completed),
            sub("r8", "s4", Some("live-after-side"), Running),
        ],
    );
    let forest = build("R", &group);
    assert_eq!(
        shape(&group, &forest.agents),
        [
            "live-parent<-",
            "live-grandchild<live-parent",
            "live-under-root<-",
            "live-after-side<live-parent",
        ]
    );
    assert_eq!(
        forest.counts,
        ForestCounts {
            settled: 4,
            from_side_chats: 1,
            ..ForestCounts::default()
        }
    );
}

#[test]
fn older_running_row_superseded_by_newer_completed_row_is_skipped() {
    use SourceStatus::{Completed, Running};
    let mut old_run = sub("s1", "R", Some("a"), Running);
    old_run.started_at = Some("2026-01-01".into());
    old_run.updated_at = "2026-09-09".into();
    let mut newer_done = sub("s2", "R", Some("a"), Completed);
    newer_done.started_at = Some("2026-02-01".into());
    newer_done.updated_at = "2026-02-01".into();
    let mut group = group(vec![agent("a", "R")], vec![old_run, newer_done]);
    for _ in 0..2 {
        group.subs.rotate_left(1);
        let forest = build("R", &group);
        assert!(forest.agents.is_empty());
        assert_eq!(
            forest.counts,
            ForestCounts {
                settled: 1,
                ..ForestCounts::default()
            }
        );
    }
}

#[test]
fn random_groups_keep_every_invariant() {
    let mut random = Random(7);
    for _ in 0..500 {
        let mut group = random.group();
        let tree = build("R", &group);
        let before = shape(&group, &tree.agents);
        assert_eq!(tree.counts.unreached, 0);

        let latest = super::latest_subs(&group.subs);
        let placed = tree.agents.iter().map(|agent| name(&group, agent.source));
        let living = group
            .threads
            .iter()
            .filter(|row| {
                row.relation == Relation::Subagent
                    && !row.deleted
                    && latest
                        .get(row.id.as_str())
                        .is_some_and(|&(best, _)| group.subs[best].status.is_live())
            })
            .map(|row| row.id.clone());
        let leaves = group
            .subs
            .iter()
            .filter(|row| row.child_thread.is_none() && row.status.is_live());
        let expected: BTreeSet<String> = living
            .chain(leaves.map(|row| format!("sub:{}", row.id)))
            .collect();
        assert_eq!(tree.agents.len(), expected.len());
        assert_eq!(placed.collect::<BTreeSet<_>>(), expected);

        let caps = |forest: &Forest, group: &RawGroup| -> Vec<Vec<String>> {
            (0..=forest.agents.len())
                .map(|limit| shape(group, &cap(forest, limit)))
                .collect()
        };
        let kept = caps(&tree, &group);
        assert!(depth(&tree.agents) <= MAX_DEPTH);
        assert!(
            kept.iter()
                .enumerate()
                .all(|(limit, kept)| kept.len() <= limit)
        );
        assert!(kept.is_sorted_by_key(Vec::len));
        assert_eq!(kept.last().map(Vec::len), Some(tree.agents.len()));

        random.shuffle(&mut group.threads);
        random.shuffle(&mut group.subs);
        let again = build("R", &group);
        assert_eq!(shape(&group, &again.agents), before);
        assert_eq!(caps(&again, &group), kept);
        assert_eq!(again.counts, tree.counts);
    }
}

#[test]
fn five_thousand_rows_finish_quickly() {
    const ROWS: usize = 5_000;
    let id = |n: usize| format!("n{n:05}");
    let chain = |first: &str| {
        let mut rows: Vec<RawThread> = (1..ROWS).map(|n| agent(&id(n), &id(n - 1))).collect();
        rows.push(agent(&id(0), first));
        rows
    };
    let star = (0..ROWS).map(|n| agent(&id(n), "R")).collect();
    let mut groups = BTreeMap::from([
        ("chain", root_with(chain("R"))),
        ("cycle", root_with(chain(&id(ROWS - 1)))),
        ("orphan", root_with(chain("gone"))),
        ("star", root_with(star)),
    ]);
    let mut duplicates = root_with(vec![agent("a", "R")]);
    duplicates.subs = (0..ROWS)
        .map(|n| sub(&id(n), "R", Some("a"), SourceStatus::Running))
        .collect();
    groups.insert("duplicates", duplicates);

    for (label, group) in &groups {
        let start = Instant::now();
        let forest = build("R", group);
        let kept = cap(&forest, 200);
        let spent = start.elapsed();
        assert!(spent < Duration::from_secs(2), "{label} took {spent:?}");
        let found = match *label {
            "duplicates" => 1,
            "cycle" | "orphan" => 0,
            _ => ROWS,
        };
        assert_eq!(forest.agents.len(), found, "{label}");
        assert_eq!(kept.len(), found.min(200), "{label}");
        assert!(depth(&forest.agents) <= MAX_DEPTH, "{label}");
    }
}

#[test]
fn allocate_is_fair_and_bounded() {
    assert_eq!(allocate(&[], 800), [0; 0]);
    assert_eq!(allocate(&[5, 0, 9], 0), [0, 0, 0]);
    assert_eq!(allocate(&[2, 100, 3, 100], 50), [2, 23, 3, 22]);
    assert_eq!(
        allocate(&[u32::MAX, u32::MAX], u32::MAX),
        [1 << 31, (1 << 31) - 1]
    );

    let mut random = Random(11);
    for _ in 0..3_000 {
        let size = 1 + random.below(8);
        let mut demand: Vec<u32> = (0..size)
            .map(|_| u32::try_from(random.below(20)).unwrap())
            .collect();
        let budget = u32::try_from(random.below(90)).unwrap();
        let shares = allocate(&demand, budget);
        let wanted: u32 = demand.iter().sum();
        assert_eq!(shares.iter().sum::<u32>(), wanted.min(budget));
        assert!(
            shares
                .iter()
                .zip(&demand)
                .all(|(share, want)| share <= want)
        );
        let most = shares.iter().max().unwrap();
        for (share, want) in shares.iter().zip(&demand) {
            assert!(share == want || share + 1 >= *most, "{demand:?} {budget}");
        }
        let more = allocate(&demand, budget + 1);
        assert!(shares.iter().zip(&more).all(|(less, more)| less <= more));

        let gone = random.below(size);
        let mut others = shares;
        demand.remove(gone);
        others.remove(gone);
        let after = allocate(&demand, budget);
        assert!(
            others
                .iter()
                .zip(&after)
                .all(|(before, after)| before <= after)
        );
    }
}
