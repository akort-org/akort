// SPDX-License-Identifier: AGPL-3.0-only
//! Refuses to stage or commit an Umcode source that no longer is what its preview showed.

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_proto::v1::{self, IssueCode};

use super::preview::resolve_aliased_source_path;
use super::source::{LoadedThreadTurns, MigrationPlan, MigrationThread};
use super::umcode::{OVER_LIMIT, SkippedMarker};
use crate::error::{Rejection, issue};

const VANISHED: &str = "No longer among the listed Umcode threads, so not imported";

fn preview_again(what: &str) -> Rejection {
    issue(IssueCode::SnapshotExpired).with_reason(&format!("{what} Preview the import again."))
}

/// Compares the previewed items with the scan, and the scan with the later load; `selected` tells what is written.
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
        // An item without a title comes from an old manifest that recorded nothing to compare.
        let is_shown = item.title.is_some();
        if !selected(index, item) {
            continue;
        }
        let load = loaded
            .get(&item.source_path)
            .and_then(|turns| turns.snapshot.as_deref())
            .map(|snapshot| &snapshot.thread);
        for thread in std::iter::once(scan).chain(load) {
            if is_shown && thread.outline.is_unread_since(item.detail()) {
                return Err(unread());
            }
        }
        let moved = load.is_some_and(|load| {
            (&load.project_key, &load.workspace_root) != (&scan.project_key, &scan.workspace_root)
        });
        if moved || is_shown && is_moved(item, scan, plan) {
            return Err(preview_again(
                "A selected thread was moved to another project or folder in Umcode.",
            ));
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

/// A project that was only merged into its main repository is still the previewed place.
fn is_moved(item: &v1::ImportItem, thread: &MigrationThread, plan: &MigrationPlan) -> bool {
    if item.project_key != thread.project_key {
        let path = |key: &Option<String>| key.as_deref().map(|key| format!("project:{key}"));
        let previewed = path(&item.project_key);
        let canonical = previewed
            .as_deref()
            .map(|path| resolve_aliased_source_path(plan, path));
        return canonical != path(&thread.project_key).as_deref();
    }
    let meta = plan.item_meta.get(&thread.source_path);
    meta.is_some_and(|meta| meta.workspace_root != item.workspace_root)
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
