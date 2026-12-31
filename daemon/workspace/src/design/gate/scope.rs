// SPDX-License-Identifier: AGPL-3.0-only
//! UI scope globs and the node write scopes they are matched against.

use std::collections::BTreeMap;

use akort_proto::v1;

use crate::state::DaemonState;

/// Paths whose change needs an approved design. Repo-relative; `**` spans directories, `*` one segment.
pub const UI_GLOBS: &[&str] = &[
    "**/*.tsx",
    "**/*.jsx",
    "**/*.vue",
    "**/*.svelte",
    "**/*.css",
    "**/*.scss",
    "**/*.html",
    "**/*.akd",
    "**/*.akdesign",
    "**/*.fig",
    "**/akdesign.toml",
    "**/ui/**",
    "**/components/**",
];

/// The most scopes a listed step names as the reason it needs a design.
pub(super) const MAX_NAMED_SCOPES: usize = 8;

fn locks(state: &DaemonState) -> impl Iterator<Item = &v1::FileLock> {
    #[cfg(test)]
    walks::count();
    state.rows::<v1::FileLock>().values()
}

/// How often this thread walked all file locks.
#[cfg(test)]
pub(super) mod walks {
    use std::cell::Cell;

    thread_local!(static WALKS: Cell<usize> = const { Cell::new(0) });

    pub(super) fn count() {
        WALKS.set(WALKS.get() + 1);
    }

    pub(in super::super) fn take() -> usize {
        WALKS.take()
    }
}

/// True when `grant` (canonical exact file or `/`-marked directory) covers `scope` (exact file or `/`-marked directory).
pub fn scope_covers(grant: &str, scope: &str) -> bool {
    if grant == scope {
        return true;
    }
    match grant.strip_suffix('/') {
        Some(dir) => scope
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/')),
        None => false,
    }
}

pub(super) fn node_covers_scope(state: &DaemonState, node_id: &str, scope: &str) -> bool {
    locks(state)
        .any(|lock| lock.holder_lane_id == node_id && scope_covers(&lock.canonical_path, scope))
}

pub fn is_ui_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    UI_GLOBS.iter().any(|glob| {
        let pattern: Vec<&str> = glob.split('/').collect();
        glob_match(&pattern, &segments)
    })
}

fn glob_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| glob_match(rest, &path[skip..])),
        Some((segment, rest)) => path
            .split_first()
            .is_some_and(|(head, tail)| segment_match(segment, head) && glob_match(rest, tail)),
    }
}

fn segment_match(pattern: &str, segment: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            segment.len() >= prefix.len() + suffix.len()
                && segment.starts_with(prefix)
                && segment.ends_with(suffix)
        }
        None => pattern == segment,
    }
}

/// A grant scope is UI when it is a file matching a UI glob, or a `/`-marked directory a UI glob can match inside.
pub fn is_ui_scope(scope: &str) -> bool {
    match scope.strip_suffix('/') {
        Some(dir) => {
            let segments: Vec<&str> = dir.split('/').collect();
            UI_GLOBS.iter().any(|glob| {
                let pattern: Vec<&str> = glob.split('/').collect();
                glob_matches_inside(&pattern, &segments)
            })
        }
        None => is_ui_path(scope),
    }
}

/// True when `pattern` matches some path strictly beneath the directory `dir`.
fn glob_matches_inside(pattern: &[&str], dir: &[&str]) -> bool {
    match pattern.split_first() {
        None => false,
        Some((&"**", rest)) => {
            rest.is_empty() || (0..=dir.len()).any(|skip| glob_matches_inside(rest, &dir[skip..]))
        }
        Some((segment, rest)) => match dir.split_first() {
            None => true,
            Some((head, tail)) => segment_match(segment, head) && glob_matches_inside(rest, tail),
        },
    }
}

fn locks_in_ui_scope(state: &DaemonState, node: &v1::PlanNode) -> bool {
    locks(state).any(|lock| lock.holder_lane_id == node.id && is_ui_scope(&lock.canonical_path))
}

/// The UI scopes that each step passing `is_listed` holds, up to [`MAX_NAMED_SCOPES`] each, in one walk over all locks.
pub(super) fn ui_locks_by_holder(
    state: &DaemonState,
    is_listed: impl Fn(&str) -> bool,
) -> BTreeMap<&str, Vec<&str>> {
    let mut held: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for lock in locks(state).filter(|lock| is_listed(&lock.holder_lane_id)) {
        let scopes = held.entry(&lock.holder_lane_id).or_default();
        name_ui_scope(scopes, &lock.canonical_path);
    }
    held
}

/// Adds `scope` to `named` if it is a new UI scope and there is room.
pub(super) fn name_ui_scope<'a>(named: &mut Vec<&'a str>, scope: &'a str) {
    if named.len() < MAX_NAMED_SCOPES && !named.contains(&scope) && is_ui_scope(scope) {
        named.push(scope);
    }
}

/// What the owner of `node` declared when it was spawned.
pub(super) fn declared_files<'a>(state: &'a DaemonState, node: &v1::PlanNode) -> &'a [String] {
    state
        .internal
        .agents
        .get(&node.owner)
        .map(|meta| meta.owned_files.as_slice())
        .unwrap_or_default()
}

/// The node's effective write scope: its lock scopes, plus its owner's declared files and `extra_files`, matched exactly.
pub(super) fn in_ui_scope(
    state: &DaemonState,
    node: &v1::PlanNode,
    extra_files: &[String],
) -> bool {
    extra_files
        .iter()
        .chain(declared_files(state, node))
        .any(|path| is_ui_scope(path))
        || locks_in_ui_scope(state, node)
}
