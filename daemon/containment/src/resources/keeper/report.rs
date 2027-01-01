//! What the owner is told about each project's limit.

use std::collections::BTreeMap;

use super::world::World;
use super::{LimitState, ProjectState};
use crate::resources::ProjectLimit;
use crate::resources::limits::{Home, Slice, gb};

/// Something may still change without a new wish, so the keeper looks again.
pub(super) fn waits(world: &World, states: &BTreeMap<String, ProjectState>) -> bool {
    world.unplaced.is_none()
        || world.unplaced_unread.is_some()
        || states
            .values()
            .any(|state| !matches!(state.limit, LimitState::None | LimitState::Applied))
}

fn unplaced_unread_detail(error: Option<&str>) -> String {
    match error {
        Some(error) => {
            format!("Older sessions outside the memory limit could not be checked: {error}")
        }
        None => "Older sessions outside the memory limit could not be checked yet.".to_owned(),
    }
}

fn unplaced_detail(max: u64, unplaced: usize) -> String {
    match unplaced {
        1 => format!(
            "Limited to {}, but 1 older session still runs outside the limit. The limit holds for it once it has stopped.",
            gb(max)
        ),
        count => format!(
            "Limited to {}, but {count} older sessions still run outside the limit. The limit holds for them once they have stopped.",
            gb(max)
        ),
    }
}

pub(super) fn states(
    world: &World,
    wishes: &BTreeMap<String, ProjectLimit>,
) -> BTreeMap<String, ProjectState> {
    let mut states: BTreeMap<String, ProjectState> = wishes
        .iter()
        .filter(|(_, wish)| wish.max_bytes.is_some())
        .map(|(project, wish)| (project.clone(), state(world, project, *wish)))
        .collect();
    for project in world.projects.keys() {
        if !states.contains_key(project) {
            let state = state(world, project, ProjectLimit::default());
            states.insert(project.clone(), state);
        }
    }
    states
}

/// Nobody moves a limit any more, but the kernel still enforces what was last read back.
pub(super) fn after_crash(
    last: &BTreeMap<String, ProjectState>,
    wishes: &BTreeMap<String, ProjectLimit>,
) -> BTreeMap<String, ProjectState> {
    let wished = wishes
        .iter()
        .filter(|(_, wish)| wish.max_bytes.is_some())
        .map(|(project, _)| project);
    let enforced = last
        .iter()
        .filter(|(_, state)| state.max_bytes.is_some() || state.high_bytes.is_some())
        .map(|(project, _)| project);
    wished
        .chain(enforced)
        .map(|project| {
            let last = last.get(project);
            let state = ProjectState {
                limit: LimitState::Failed,
                detail: "Memory limits stopped working. Restart Akort to continue.".to_owned(),
                max_bytes: last.and_then(|last| last.max_bytes),
                high_bytes: last.and_then(|last| last.high_bytes),
            };
            (project.clone(), state)
        })
        .collect()
}

fn state(world: &World, project: &str, wish: ProjectLimit) -> ProjectState {
    let unread = world.unread.get(project).or(world.shared_unread.as_ref());
    let Some(now) = world.projects.get(project) else {
        let why = unread.map_or("they were not read yet", String::as_str);
        return ProjectState {
            limit: LimitState::Failed,
            detail: format!("This project's memory groups cannot be read: {why}"),
            max_bytes: None,
            high_bytes: None,
        };
    };
    let seen = match now.home {
        Home::Own => now.own,
        Home::Shared => now.child,
    };
    let mut slices = vec![
        Slice::Own(project.to_owned()),
        Slice::Child(project.to_owned()),
    ];
    // While its agents run in the shared slice, nothing waits for room there yet.
    if now.home == Home::Own || now.empty {
        slices.push(Slice::Shared);
    }
    let failed = slices.iter().find_map(|slice| world.failed.get(slice));
    let short = slices.iter().find_map(|slice| world.short.get(slice));
    let reached =
        now.home == Home::Own && seen.max == wish.max_bytes && seen.high == wish.high_bytes;
    let unplaced = world
        .unplaced
        .as_ref()
        .map(|counts| counts.get(project).copied().unwrap_or(0));
    let (limit, mut detail) = match wish.max_bytes {
        _ if unread.is_some() => (
            LimitState::Failed,
            format!(
                "This project's memory groups cannot be read: {}",
                unread.map_or("", String::as_str)
            ),
        ),
        None if now.home == Home::Shared && seen.max.is_none() => (LimitState::None, String::new()),
        Some(_) if reached && unplaced.is_none() => (
            LimitState::Failed,
            unplaced_unread_detail(world.unplaced_unread.as_deref()),
        ),
        Some(max) if reached && unplaced.is_some_and(|count| count > 0) => (
            LimitState::WaitingForAgents,
            unplaced_detail(max, unplaced.unwrap_or(0)),
        ),
        Some(max) if reached => (
            LimitState::Applied,
            format!("Limited to {} and protected from other projects.", gb(max)),
        ),
        _ if failed.is_some() => (
            LimitState::Failed,
            format!(
                "The limit could not be changed: {}",
                failed.map_or("", String::as_str)
            ),
        ),
        None => (
            LimitState::WaitingForAgents,
            format!(
                "The old limit{} stays until this project's running agents have stopped.",
                seen.max
                    .map(|max| format!(" of {}", gb(max)))
                    .unwrap_or_default()
            ),
        ),
        Some(max) => match short {
            Some(short) => (
                LimitState::WaitingForMemory,
                format!(
                    "Waiting for memory: {} are in use, which is too close to the new limit of {}. Akort tries again \
                     when something ends, and every minute.",
                    gb(short.current),
                    gb(short.target)
                ),
            ),
            None if now.home == Home::Shared && seen.max == Some(max) && unplaced.is_none() => (
                LimitState::Failed,
                unplaced_unread_detail(world.unplaced_unread.as_deref()),
            ),
            None if now.home == Home::Shared
                && seen.max == Some(max)
                && unplaced.is_some_and(|count| count > 0) =>
            {
                (
                    LimitState::WaitingForAgents,
                    unplaced_detail(max, unplaced.unwrap_or(0)),
                )
            }
            None if now.home == Home::Shared && seen.max == Some(max) => (
                LimitState::Capped,
                format!(
                    "Limited to {}. Protected from other projects once its running agents have stopped.",
                    gb(max)
                ),
            ),
            None => (
                LimitState::WaitingForMemory,
                format!("The limit is being changed to {}.", gb(max)),
            ),
        },
    };
    if now.killed > 0 {
        detail.push_str(&format!(
            " While the limit was changed, the system ended {} of this project's processes.",
            now.killed
        ));
    }
    ProjectState {
        limit,
        detail: detail.trim_start().to_owned(),
        max_bytes: seen.max,
        high_bytes: seen.high,
    }
}
