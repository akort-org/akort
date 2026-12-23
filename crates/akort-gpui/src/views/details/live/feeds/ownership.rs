//! Who holds which files, and the worktrees of the mission's plan.

use super::*;
use crate::views::plan::locks::{
    FileLockConflict, WorktreeRow, collect_worktree_rows, file_lock_conflicts,
};

/// The mission's file locks and worktrees. The snapshot's own locks miss every grant made after it loaded.
pub(in crate::views::details) struct Ownership {
    pub(in crate::views::details) locks: Listing<v1::FileLock>,
    /// Locks whose holder leads to no mission in the snapshot; they may be another mission's.
    pub(in crate::views::details) unresolved: Vec<v1::FileLock>,
    /// Over every lock on the host, so a clash with another mission counts.
    pub(in crate::views::details) conflicts: Vec<FileLockConflict>,
    pub(in crate::views::details) worktrees: Vec<WorktreeRow>,
    /// Worktrees of plan nodes that lead to no mission.
    pub(in crate::views::details) unplaced_worktrees: Vec<WorktreeRow>,
    nodes: MissionNodes,
}

impl Ownership {
    /// The lane's version from before its files were read; `None` when the host didn't list the lane or it never had files.
    pub(in crate::views::details) fn lane_version(&self, lane_id: &str) -> Option<u64> {
        let version = self.nodes.versions.get(lane_id).copied();
        version.filter(|version| *version > 0)
    }
}

fn holder_mission(
    snapshot: &StoreSnapshot,
    nodes: &MissionNodes,
    holder_id: &str,
) -> Option<String> {
    nodes
        .mission_of(snapshot, holder_id)
        .or_else(|| snapshot.agent_mission(holder_id))
}

/// Worktrees of the nodes `keep` accepts, by the plan view's rules but with the fetched locks.
fn worktrees(
    snapshot: &StoreSnapshot,
    mission_nodes: &MissionNodes,
    locks: &Arc<BTreeMap<String, v1::FileLock>>,
    keep: impl Fn(Option<&str>) -> bool,
) -> Vec<WorktreeRow> {
    let nodes = snapshot
        .plan_nodes
        .iter()
        .filter(|(id, _)| keep(mission_nodes.mission_of(snapshot, id).as_deref()))
        .map(|(id, node)| (id.clone(), node.clone()))
        .collect();
    collect_worktree_rows(&StoreSnapshot {
        plan_nodes: Arc::new(nodes),
        file_locks: locks.clone(),
        ..snapshot.clone()
    })
}

impl Feed for Ownership {
    const NOUN: &'static str = "file owners";

    fn slot(feeds: &mut Feeds) -> &mut Slot<Self> {
        &mut feeds.ownership
    }

    fn load(source: Source) -> Rpc<Self> {
        Box::pin(async move {
            // Before the locks: a file granted while they are read then has a newer version than the one a release sends.
            let nodes = MissionNodes::load(&source).await?;
            let mut locks = list!(
                source.client,
                list_file_locks,
                ListFileLocksRequest {
                    repo_id: String::new()
                },
                v1::Direction::Forward,
                MAX_PAGES
            );
            let snapshot = &source.snapshot;
            let conflicts = file_lock_conflicts(&locks.rows);
            let every_lock = Arc::new(
                locks
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(index, lock)| (index.to_string(), lock.clone()))
                    .collect(),
            );
            let mission = Some(source.mission_id.as_str());
            let worktrees_of = |wanted: Option<&str>| {
                worktrees(snapshot, &nodes, &every_lock, |mission| mission == wanted)
            };
            let mut unresolved = Vec::new();
            locks.rows.retain(|lock| {
                let holder = holder_mission(snapshot, &nodes, &lock.holder_lane_id);
                if holder.is_none() {
                    unresolved.push(lock.clone());
                }
                holder.as_deref() == mission
            });
            if !unresolved.is_empty() {
                tracing::warn!(
                    unresolved = unresolved.len(),
                    "file locks are held by nodes that lead to no known mission"
                );
            }
            Ok(Self {
                worktrees: worktrees_of(mission),
                unplaced_worktrees: worktrees_of(None),
                locks,
                unresolved,
                conflicts,
                nodes,
            })
        })
    }

    fn is_empty(&self) -> bool {
        self.locks.rows.is_empty()
            && self.unresolved.is_empty()
            && self.worktrees.is_empty()
            && self.unplaced_worktrees.is_empty()
    }

    fn cut_note(&self) -> Option<String> {
        joined([self.locks.cut_note("file locks"), self.nodes.cut_note()])
    }
}
