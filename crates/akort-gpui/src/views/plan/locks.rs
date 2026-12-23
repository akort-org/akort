//! File lock conflicts, ownership rows and worktree rows.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use akort_client::StoreSnapshot;

use super::labels::{humanize_node_id, plan_node_title};
use super::readiness::associated_pr_for_lane;
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::views) struct FileLockConflict {
    pub(in crate::views) repo_id: String,
    pub(in crate::views) path: String,
    pub(in crate::views) holders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnershipLockRow {
    pub(super) file: String,
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) lock_label: String,
    pub(super) conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::views) struct WorktreeRow {
    pub(in crate::views) repo: String,
    pub(in crate::views) branch: String,
    pub(in crate::views) owner: String,
    pub(in crate::views) status: String,
}

pub(in crate::views) fn file_lock_conflicts<'a>(
    locks: impl IntoIterator<Item = &'a v1::FileLock>,
) -> Vec<FileLockConflict> {
    let mut holders_by_path: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for lock in locks {
        if lock.canonical_path.trim().is_empty() || lock.holder_lane_id.trim().is_empty() {
            continue;
        }
        holders_by_path
            .entry((lock.repo_id.as_str(), lock.canonical_path.as_str()))
            .or_default()
            .insert(lock.holder_lane_id.as_str());
    }
    holders_by_path
        .into_iter()
        .filter(|(_, holders)| holders.len() > 1)
        .map(|((repo_id, path), holders)| FileLockConflict {
            repo_id: repo_id.to_owned(),
            path: path.to_owned(),
            holders: holders.into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

pub(super) fn node_has_file_conflict(snapshot: &StoreSnapshot, node_id: &str) -> bool {
    if node_id.is_empty() || snapshot.file_locks.is_empty() {
        return false;
    }
    file_lock_conflicts(snapshot.file_locks.values())
        .iter()
        .any(|conflict| conflict.holders.iter().any(|holder| holder == node_id))
}

pub(super) fn collect_ownership_locks(snapshot: &StoreSnapshot) -> Vec<OwnershipLockRow> {
    let conflicts: HashSet<(String, String)> = file_lock_conflicts(snapshot.file_locks.values())
        .into_iter()
        .map(|c| (c.repo_id, c.path))
        .collect();
    let mut grouped: BTreeMap<(String, String), (BTreeSet<String>, u64)> = BTreeMap::new();
    for lock in snapshot.file_locks.values() {
        if lock.canonical_path.trim().is_empty() {
            continue;
        }
        let entry = grouped
            .entry((lock.repo_id.clone(), lock.canonical_path.clone()))
            .or_insert_with(|| (BTreeSet::new(), 0));
        if !lock.holder_lane_id.trim().is_empty() {
            let label = snapshot
                .plan_nodes
                .get(&lock.holder_lane_id)
                .map(plan_node_title)
                .unwrap_or_else(|| humanize_node_id(&lock.holder_lane_id));
            entry.0.insert(label);
        }
        entry.1 = entry.1.max(lock.ownership_version);
    }
    grouped
        .into_iter()
        .map(|((repo_id, file), (owners, version))| {
            let conflict = conflicts.contains(&(repo_id.clone(), file.clone()));
            let owner = if owners.is_empty() {
                "Unassigned".to_owned()
            } else {
                owners.into_iter().collect::<Vec<_>>().join(" / ")
            };
            let repo = if repo_id.trim().is_empty() {
                "—".to_owned()
            } else {
                repo_id
            };
            let lock_label = if conflict {
                format!("Exclusive · v{version} · Conflict")
            } else {
                format!("Exclusive · v{version}")
            };
            OwnershipLockRow {
                file,
                owner,
                repo,
                lock_label,
                conflict,
            }
        })
        .collect()
}

pub(in crate::views) fn collect_worktree_rows(snapshot: &StoreSnapshot) -> Vec<WorktreeRow> {
    let conflicts = file_lock_conflicts(snapshot.file_locks.values());
    let mut rows = Vec::new();
    for node in snapshot.plan_nodes.values() {
        let linked_pr = associated_pr_for_lane(snapshot, &node.id);
        let worktree = node.worktree_ref.as_ref();
        if worktree.is_none() && linked_pr.is_none() {
            continue;
        }
        let repo = linked_pr
            .map(|pr| pr.repo_id.as_str())
            .filter(|r| !r.trim().is_empty())
            .or_else(|| {
                worktree
                    .map(|r| r.environment_id.as_str())
                    .filter(|e| !e.trim().is_empty())
            })
            .unwrap_or("workspace")
            .to_owned();
        let branch = linked_pr
            .map(|pr| pr.branch.as_str())
            .filter(|b| !b.trim().is_empty())
            .or_else(|| {
                worktree
                    .map(|r| r.id.as_str())
                    .filter(|id| !id.trim().is_empty())
            })
            .unwrap_or("—")
            .to_owned();
        let owner = plan_node_title(node);
        let conflict_path = conflicts
            .iter()
            .find(|c| c.holders.iter().any(|h| h == &node.id))
            .map(|c| c.path.as_str());
        let sha = linked_pr
            .map(|pr| pr.head_sha.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                node.reviewed_sha
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });
        let status = if let Some(path) = conflict_path {
            format!("Conflict on {path}")
        } else if node.verdict == Some(v1::Verdict::Approve as i32) {
            match sha {
                Some(sha) => format!("Verified · {sha}"),
                None => "Verified".to_owned(),
            }
        } else if let Some(sha) = sha {
            format!("Active · {sha}")
        } else {
            "Active".to_owned()
        };
        rows.push(WorktreeRow {
            repo,
            branch,
            owner,
            status,
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::session::DesktopSession;
    use crate::views::plan::card::node_status;
    use crate::views::plan::summary::plan_revision;

    #[gpui::test]
    fn plan_never_hardcodes_node_location_stream_conflict_without_real_file_locks(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-live-test".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        let node = v1::PlanNode {
            id: "node-location-stream".to_owned(),
            title: Some("Custom stream".to_owned()),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            ..Default::default()
        };
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.plan_nodes = Arc::new(BTreeMap::from([(node.id.clone(), node.clone())]));
            s.snapshot = Arc::new(snap);
        });
        session.read_with(cx, |s, _| {
            assert_ne!(
                node_status(s, &node).label,
                "File conflict",
                "must not hardcode conflict on node-location-stream when file_locks is empty"
            );
        });

        // Real multi-holder file locks trigger conflicts dynamically on any lane ID.
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.plan_nodes = Arc::new(BTreeMap::from([
                (
                    "lane-alpha".to_owned(),
                    v1::PlanNode {
                        id: "lane-alpha".to_owned(),
                        title: Some("Alpha worker".to_owned()),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        revision: 4,
                        worktree_ref: Some(v1::Ref {
                            kind: "worktree".to_owned(),
                            id: "feat/alpha".to_owned(),
                            revision: 1,
                            environment_id: "repo-core".to_owned(),
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "lane-beta".to_owned(),
                    v1::PlanNode {
                        id: "lane-beta".to_owned(),
                        title: Some("Beta worker".to_owned()),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        revision: 2,
                        ..Default::default()
                    },
                ),
            ]));
            snap.file_locks = Arc::new(BTreeMap::from([
                (
                    "lock-1".to_owned(),
                    v1::FileLock {
                        repo_id: "repo-core".to_owned(),
                        canonical_path: "src/engine.rs".to_owned(),
                        holder_lane_id: "lane-alpha".to_owned(),
                        ownership_version: 2,
                        ..Default::default()
                    },
                ),
                (
                    "lock-2".to_owned(),
                    v1::FileLock {
                        repo_id: "repo-core".to_owned(),
                        canonical_path: "src/engine.rs".to_owned(),
                        holder_lane_id: "lane-beta".to_owned(),
                        ownership_version: 2,
                        ..Default::default()
                    },
                ),
            ]));
            s.snapshot = Arc::new(snap);
        });

        session.read_with(cx, |s, _| {
            assert_eq!(plan_revision(&s.snapshot), 4);
            let alpha = s.snapshot.plan_nodes.get("lane-alpha").expect("alpha");
            assert_eq!(node_status(s, alpha).label, "File conflict");
            let rows = collect_ownership_locks(&s.snapshot);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].file, "src/engine.rs");
            assert_eq!(rows[0].repo, "repo-core");
            assert!(rows[0].conflict);
            assert!(rows[0].owner.contains("Alpha worker"));
            assert!(rows[0].owner.contains("Beta worker"));

            let worktrees = collect_worktree_rows(&s.snapshot);
            assert_eq!(worktrees.len(), 1);
            assert_eq!(worktrees[0].branch, "feat/alpha");
            assert_eq!(worktrees[0].status, "Conflict on src/engine.rs");

            // Clearing snapshot.file_locks immediately clears conflicts (F929: no stale view cache).
            let mut cleared = (*s.snapshot).clone();
            cleared.file_locks = Arc::new(BTreeMap::new());
            assert!(file_lock_conflicts(cleared.file_locks.values()).is_empty());
            assert!(!node_has_file_conflict(&cleared, "lane-alpha"));
            assert!(collect_ownership_locks(&cleared).is_empty());

            // Empty snapshot has zero locks, zero worktrees, revision 0, and zero Atlas strings.
            let empty = StoreSnapshot::default();
            assert_eq!(plan_revision(&empty), 0);
            assert!(collect_ownership_locks(&empty).is_empty());
            assert!(collect_worktree_rows(&empty).is_empty());
            assert!(!node_has_file_conflict(&empty, "node-location-stream"));
        });
    }
}
