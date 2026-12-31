//! The pure planner of project memory limits: no IO, no clock. It names one step at a time from what was read back
//! towards the stored wish, so a restart at any point continues from the real values.

use std::collections::{BTreeMap, BTreeSet};

use super::slices::SliceUsage;
use super::{MIN_LIMIT_MIB, MIN_SHARED_BYTES, ProjectLimit};

#[cfg(test)]
mod tests;

const MIB: u64 = 1 << 20;
const MIN_MARGIN: u64 = 256 * MIB;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slice {
    /// Above all projects without a limit.
    Shared,
    /// A project's own slice.
    Own(String),
    /// A project's slice below `Shared`.
    Child(String),
}

impl Slice {
    pub fn project(&self) -> Option<&str> {
        match self {
            Self::Shared => None,
            Self::Own(project) | Self::Child(project) => Some(project),
        }
    }
}

/// The one slice a project's launches go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    Own,
    Shared,
}

/// One project as last read; a slice that does not exist is the default: empty and without a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeenProject {
    pub home: Home,
    pub own: SliceUsage,
    pub child: SliceUsage,
    /// Its home is empty and no launch permit for it is out.
    pub movable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Observed {
    pub shared: SliceUsage,
    pub projects: BTreeMap<String, SeenProject>,
    /// Slices whose change failed or waits for memory: left as they are until they are tried again.
    pub held: BTreeSet<Slice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// First phase of a decrease to `target`: only `memory.high` moves, to the new limit minus the margin.
    Soften {
        slice: Slice,
        target: u64,
        high: u64,
    },
    /// Second phase: nothing may be written until usage is at or below `below`.
    Wait {
        slice: Slice,
        target: u64,
        below: u64,
    },
    /// Usage was seen at or below `below`: the hard limit may move, `memory.high` stays.
    Harden {
        slice: Slice,
        target: u64,
        below: u64,
    },
    /// Everything that cannot end a process: increases, clearing, and the last phase of a decrease.
    Set {
        slice: Slice,
        max: Option<u64>,
        high: Option<u64>,
    },
    /// The project's home changes; it is empty and nothing is being launched.
    Move { project: String, to: Home },
}

fn whole_mib(bytes: u64) -> u64 {
    bytes - bytes % MIB
}

/// How far below a new limit usage must be before the limit is written.
pub fn margin(limit: u64) -> u64 {
    MIN_MARGIN.max((limit / 20).next_multiple_of(MIB))
}

/// The wish as the kernel can hold it; a `high` without a `max` is no limit.
fn wish_of(wishes: &BTreeMap<String, ProjectLimit>, project: &str) -> ProjectLimit {
    let wish = wishes.get(project).copied().unwrap_or_default();
    ProjectLimit {
        max_bytes: wish.max_bytes.map(whole_mib),
        high_bytes: wish.max_bytes.and(wish.high_bytes).map(whole_mib),
    }
}

fn holds(seen: &SliceUsage, limit: ProjectLimit) -> bool {
    seen.max == limit.max_bytes && seen.high == limit.high_bytes
}

/// The next step that brings one slice to `goal`; a decrease goes through its phases.
fn toward(slice: Slice, seen: &SliceUsage, goal: ProjectLimit) -> Option<Step> {
    if let Some(target) = goal.max_bytes
        && seen.max.is_none_or(|max| max > target)
    {
        let below = target.saturating_sub(margin(target));
        return Some(if seen.high.is_none_or(|high| high > below) {
            Step::Soften {
                slice,
                target,
                high: below,
            }
        } else if seen.current > below {
            Step::Wait {
                slice,
                target,
                below,
            }
        } else {
            Step::Harden {
                slice,
                target,
                below,
            }
        });
    }
    (!holds(seen, goal)).then_some(Step::Set {
        slice,
        max: goal.max_bytes,
        high: goal.high_bytes,
    })
}

/// A step of one project that takes nothing from the pool.
fn project_step(
    project: &str,
    now: &SeenProject,
    wish: ProjectLimit,
    held: &BTreeSet<Slice>,
) -> Option<Step> {
    let own = Slice::Own(project.to_owned());
    let child = Slice::Child(project.to_owned());
    if now.home == Home::Own
        && let Some(want) = wish.max_bytes
        && !held.contains(&own)
    {
        let goal = match now.own.max {
            // The raise itself is paid for below; until then no soft limit of an abandoned decrease stays.
            Some(max) if max < want => ProjectLimit {
                max_bytes: Some(max),
                high_bytes: wish.high_bytes.filter(|high| *high <= max),
            },
            _ => wish,
        };
        if let Some(step) = toward(own.clone(), &now.own, goal) {
            return Some(step);
        }
    }
    let child_follows = now.home == Home::Shared || wish.max_bytes.is_none();
    if child_follows
        && !held.contains(&child)
        && let Some(step) = toward(child, &now.child, wish)
    {
        return Some(step);
    }
    match now.home {
        Home::Own => {
            (wish.max_bytes.is_none() && now.movable && holds(&now.child, ProjectLimit::default()))
                .then(|| Step::Move {
                    project: project.to_owned(),
                    to: Home::Shared,
                })
        }
        Home::Shared => (!(wish.max_bytes.is_some() && now.movable)
            && !holds(&now.own, ProjectLimit::default())
            && !held.contains(&own))
        .then_some(Step::Set {
            slice: own,
            max: None,
            high: None,
        }),
    }
}

/// The next single step from the observed state towards the wish, keeping M1 and M2. None: nothing to do.
/// `Step::Wait` comes only when no other step is possible.
pub fn next_step(
    pool: u64,
    wishes: &BTreeMap<String, ProjectLimit>,
    seen: &Observed,
) -> Option<Step> {
    let pool = whole_mib(pool);
    let mut waiting = None;
    let mut own_decrease_waits = false;
    for (project, now) in &seen.projects {
        match project_step(project, now, wish_of(wishes, project), &seen.held) {
            Some(step @ Step::Wait { .. }) => {
                own_decrease_waits |= matches!(
                    &step,
                    Step::Wait {
                        slice: Slice::Own(_),
                        ..
                    }
                );
                waiting.get_or_insert(step);
            }
            Some(step) => return Some(step),
            None => {}
        }
    }
    // What a running decrease frees may pay for the rest.
    if own_decrease_waits {
        return waiting;
    }
    pool_step(pool, wishes, seen).or(waiting)
}

/// The steps that share out the pool: `Shared` makes room first, then a project's own limit grows.
fn pool_step(pool: u64, wishes: &BTreeMap<String, ProjectLimit>, seen: &Observed) -> Option<Step> {
    let mut used = 0u64;
    let mut growing = Vec::new();
    for (project, now) in &seen.projects {
        let want = wish_of(wishes, project).max_bytes;
        let free = !seen.held.contains(&Slice::Own(project.clone()));
        match (now.home, want) {
            (Home::Own, _) => {
                let has = now.own.max.or(want).unwrap_or(0);
                used = used.saturating_add(has);
                if let Some(need) = want.and_then(|want| want.checked_sub(has))
                    && need > 0
                    && free
                {
                    growing.push((project, need));
                }
            }
            (Home::Shared, Some(want)) if now.movable && free => growing.push((project, want)),
            (Home::Shared, _) => {}
        }
    }
    let left = pool.saturating_sub(used);
    let shared_free = !seen.held.contains(&Slice::Shared);
    let mut room = match (shared_free, seen.shared.max) {
        (true, _) => left.saturating_sub(MIN_SHARED_BYTES),
        (false, Some(max)) => left.saturating_sub(max),
        (false, None) => 0,
    };
    let mut taken = 0;
    let mut first = None;
    for (project, need) in growing {
        if need <= room {
            room -= need;
            taken += need;
            first.get_or_insert(project);
        }
    }
    let limit = |max_bytes| ProjectLimit {
        max_bytes,
        high_bytes: None,
    };
    let Some(project) = first else {
        let limited = seen.projects.values().any(|now| now.home == Home::Own);
        return shared_free
            .then(|| toward(Slice::Shared, &seen.shared, limit(limited.then_some(left))))
            .flatten();
    };
    let goal = left - taken;
    let shared_goal = seen.shared.max.map_or(goal, |max| max.min(goal));
    if shared_free && let Some(step) = toward(Slice::Shared, &seen.shared, limit(Some(shared_goal)))
    {
        return Some(step);
    }
    let now = &seen.projects[project];
    let wish = wish_of(wishes, project);
    if holds(&now.own, wish) {
        return Some(Step::Move {
            project: project.clone(),
            to: Home::Own,
        });
    }
    Some(Step::Set {
        slice: Slice::Own(project.clone()),
        max: wish.max_bytes,
        high: wish.high_bytes,
    })
}

/// M2: while a project lives in a slice of its own, those limits and the shared one fit the pool together.
pub fn fits(pool: u64, seen: &Observed) -> bool {
    let mut own = seen
        .projects
        .values()
        .filter(|now| now.home == Home::Own)
        .map(|now| now.own.max)
        .peekable();
    if own.peek().is_none() {
        return true;
    }
    own.chain([seen.shared.max])
        .try_fold(0u64, |sum, max| sum.checked_add(max?))
        .is_some_and(|sum| sum <= pool)
}

/// `bytes` for the owner: "26 GB", "1.5 GB".
pub fn gb(bytes: u64) -> String {
    let tenths = (u128::from(bytes) * 10 + (1 << 29)) >> 30;
    match tenths % 10 {
        0 => format!("{} GB", tenths / 10),
        tenth => format!("{}.{tenth} GB", tenths / 10),
    }
}

/// What can never work on this computer, as a sentence with the numbers. `others` may include the project itself.
pub fn check_wish(
    pool: u64,
    project_id: &str,
    wish: ProjectLimit,
    others: &BTreeMap<String, ProjectLimit>,
) -> Result<(), String> {
    let Some(max) = wish.max_bytes else {
        return match wish.high_bytes {
            None => Ok(()),
            Some(high) => Err(format!(
                "Slowing down at {} needs a memory limit as well.",
                gb(high)
            )),
        };
    };
    let least = u64::from(MIN_LIMIT_MIB) * MIB;
    if max < least {
        return Err(format!(
            "A memory limit must be at least {}; {} MB is too small.",
            gb(least),
            max / MIB
        ));
    }
    if let Some(high) = wish.high_bytes
        && high > max
    {
        return Err(format!(
            "Slowing down at {} is above the memory limit of {}.",
            gb(high),
            gb(max)
        ));
    }
    let taken = others
        .iter()
        .filter(|(project, _)| project.as_str() != project_id)
        .filter_map(|(_, limit)| limit.max_bytes)
        .fold(0u64, u64::saturating_add);
    let left = whole_mib(pool)
        .saturating_sub(taken)
        .saturating_sub(MIN_SHARED_BYTES);
    if max > left {
        return Err(format!(
            "A limit of {} does not fit: projects can use {} on this computer, {} are taken by other limits and \
             at least {} must stay for projects without one. At most {} are possible.",
            gb(max),
            gb(pool),
            gb(taken),
            gb(MIN_SHARED_BYTES),
            gb(left)
        ));
    }
    Ok(())
}
