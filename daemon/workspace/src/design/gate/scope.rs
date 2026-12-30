// SPDX-License-Identifier: AGPL-3.0-only
//! UI scope globs and the node write scopes they are matched against.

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
    state
        .rows::<v1::FileLock>()
        .values()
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
    state
        .rows::<v1::FileLock>()
        .values()
        .any(|lock| lock.holder_lane_id == node.id && is_ui_scope(&lock.canonical_path))
}

/// The node's effective write scope: its lock scopes, plus its owner's declared files and `extra_files`, matched exactly.
pub(super) fn in_ui_scope(
    state: &DaemonState,
    node: &v1::PlanNode,
    extra_files: &[String],
) -> bool {
    let declared = state
        .internal
        .agents
        .get(&node.owner)
        .map(|meta| meta.owned_files.as_slice())
        .unwrap_or_default();
    extra_files
        .iter()
        .chain(declared)
        .any(|path| is_ui_scope(path))
        || locks_in_ui_scope(state, node)
}
