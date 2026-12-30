// SPDX-License-Identifier: AGPL-3.0-only
//! Refuses to stage or commit a source that no longer is what its preview showed.

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_proto::v1::{self, IssueCode};

use super::source::{self, LoadedThreadTurns, MigrationPlan, MigrationThread};
use super::umcode::{OVER_LIMIT, SkippedMarker};
use crate::error::{Rejection, issue};

fn preview_again(what: &str) -> Rejection {
    issue(IssueCode::SnapshotExpired).with_reason(&format!("{what} Preview the import again."))
}

/// Looks for parts that the preview showed and that cannot be read now; `selected` tells what is written.
pub(super) fn check_preview(
    items: &[v1::ImportItem],
    selected: impl Fn(usize, &v1::ImportItem) -> bool,
    plan: &MigrationPlan,
    loaded: &BTreeMap<String, LoadedThreadTurns>,
) -> Result<(), Rejection> {
    let notices = loaded.values().flat_map(|turns| &turns.notices);
    if has_new_notice(items, plan.markers.iter().chain(notices)) {
        return Err(unread());
    }
    let scanned: HashMap<&str, &MigrationThread> = plan
        .threads
        .iter()
        .map(|thread| (thread.source_path.as_str(), thread))
        .collect();
    for (index, item) in items.iter().enumerate() {
        let Some(thread) = scanned.get(item.source_path.as_str()) else {
            continue;
        };
        if !selected(index, item) {
            continue;
        }
        if thread.outline.is_unread_since(item.detail()) {
            return Err(unread());
        }
    }
    Ok(())
}

fn unread() -> Rejection {
    preview_again("A part of Umcode could not be read.")
}

/// The number over the limit changes with every new thread, so that notice never counts as new.
fn has_new_notice<'a>(
    items: &[v1::ImportItem],
    mut notices: impl Iterator<Item = &'a SkippedMarker>,
) -> bool {
    let shown: HashSet<&str> = items.iter().map(|item| item.source_path.as_str()).collect();
    notices.any(|notice| {
        !notice.source_path.contains(OVER_LIMIT) && !shown.contains(notice.source_path.as_str())
    })
}

/// True when a selected item is not in the scan or has another project or folder than its preview showed.
pub(super) fn has_drifted<'a>(
    mut selected: impl Iterator<Item = &'a v1::ImportItem>,
    plan: &MigrationPlan,
) -> bool {
    selected.any(|item| {
        plan.item_meta.get(&item.source_path).is_none_or(|now| {
            (&now.project_key, &now.workspace_root) != (&item.project_key, &item.workspace_root)
        })
    })
}

/// True when a selected thread was gone at its load, or a folder became a linked worktree after the scan.
pub(super) fn has_drifted_since_scan<'a>(
    selected: impl Iterator<Item = &'a v1::ImportItem>,
    plan: &MigrationPlan,
    loaded: &BTreeMap<String, LoadedThreadTurns>,
) -> bool {
    let paths: HashSet<&str> = selected.map(|item| item.source_path.as_str()).collect();
    let mut threads = plan.threads.iter();
    if threads.any(|thread| {
        paths.contains(thread.source_path.as_str()) && !loaded.contains_key(&thread.source_path)
    }) {
        return true;
    }
    let metas = paths.iter().filter_map(|path| plan.item_meta.get(*path));
    let roots: HashSet<&str> = metas
        .filter_map(|meta| meta.workspace_root.as_deref())
        .collect();
    roots.into_iter().any(source::is_in_linked_worktree)
}
