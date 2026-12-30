// SPDX-License-Identifier: AGPL-3.0-only
//! Refuses to stage or commit an Umcode source that no longer is what its preview showed.

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_proto::v1::{self, IssueCode};

use super::source::{LoadedThreadTurns, MigrationPlan, MigrationThread};
use super::umcode::{OVER_LIMIT, SkippedMarker};
use crate::error::{Rejection, issue};

const VANISHED: &str = "No longer among the listed Umcode threads, so not imported";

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
    let snapshots = loaded
        .values()
        .filter_map(|turns| turns.snapshot.as_deref());
    let notices = snapshots.flat_map(|snapshot| &snapshot.notices);
    if has_new_notice(items, plan.markers.iter().chain(notices)) {
        return Err(unread());
    }
    let scanned: HashMap<&str, &MigrationThread> = plan
        .threads
        .iter()
        .map(|thread| (thread.source_path.as_str(), thread))
        .collect();
    for (index, item) in items.iter().enumerate() {
        let Some(&scan) = scanned.get(item.source_path.as_str()) else {
            continue;
        };
        if !selected(index, item) {
            continue;
        }
        let load = loaded
            .get(&item.source_path)
            .and_then(|turns| turns.snapshot.as_deref())
            .map(|snapshot| &snapshot.thread);
        for thread in std::iter::once(scan).chain(load) {
            if thread.outline.is_unread_since(item.detail()) {
                return Err(unread());
            }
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

/// True when a written thread or project is not where its preview showed it, or `loaded` differs from the scan.
pub(super) fn has_moved(
    items: &[v1::ImportItem],
    is_written: impl Fn(&v1::ImportItem) -> bool,
    plan: &MigrationPlan,
    loaded: &BTreeMap<String, LoadedThreadTurns>,
) -> bool {
    let is_misplaced = |item: &v1::ImportItem| match plan.item_meta.get(&item.source_path) {
        Some(now) => {
            (&now.project_key, &now.workspace_root) != (&item.project_key, &item.workspace_root)
        }
        // A folder that joined another repository takes its project item away.
        None => item.item_kind.as_deref() == Some("project"),
    };
    let changed_in_load = |scan: &MigrationThread| {
        let turns = loaded.get(&scan.source_path);
        turns
            .and_then(|turns| turns.snapshot.as_deref())
            .is_some_and(|load| {
                (&load.thread.project_key, &load.thread.workspace_root)
                    != (&scan.project_key, &scan.workspace_root)
            })
    };
    let written: Vec<&v1::ImportItem> = items.iter().filter(|item| is_written(item)).collect();
    let paths: HashSet<&str> = written.iter().map(|i| i.source_path.as_str()).collect();
    written.into_iter().any(is_misplaced)
        || plan
            .threads
            .iter()
            .any(|scan| paths.contains(scan.source_path.as_str()) && changed_in_load(scan))
}

/// Shows in the item of a selected thread that it is gone.
pub(super) fn mark_vanished(item: &mut v1::ImportItem) {
    item.detail = Some(VANISHED.to_owned());
}

pub(super) fn is_thread(item: &v1::ImportItem) -> bool {
    item.item_kind.as_deref() == Some("thread")
}

pub(super) fn warn_vanished(count: u32) {
    if count > 0 {
        tracing::warn!(
            reason = "umcode_root_vanished",
            count,
            "part of an Umcode import was left out"
        );
    }
}
