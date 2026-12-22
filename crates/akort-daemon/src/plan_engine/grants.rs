//! File-ownership grants: exclusive path locks per lane and their release.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::pipelining::hooks;
use super::{MAX_GRANT_PATHS, canonical_scope, live_node, lock_key, node_target, put_node, target};
use crate::clock::ts;
use crate::error::{GuardrailKind, invalid, issue, not_found, revision_conflict};
use crate::staging::read_sealed;
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

const MAX_BATCH_GRANT_PATHS: usize = 4096;
const MAX_BATCH_GRANT_BYTES: usize = 4 << 20;

/// Newline-separated paths from a sealed `FILE_GRANT_PATHS` batch; the byte cap is checked from the recorded length before the body is read.
fn batch_paths(
    tx: &Tx,
    request: &v1::GrantFilesRequest,
    batch_ref: &v1::Ref,
) -> Result<Vec<String>, crate::error::Rejection> {
    let consumer = target(&request.meta)?.clone();
    let bound = tx
        .internal_ref()
        .staged_bindings
        .get(&batch_ref.id)
        .is_some_and(|b| b.principal_id == tx.actor && b.environment_id == tx.env);
    if !bound {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let recorded: Option<i64> = tx
        .sql
        .query_row(
            "SELECT length(body) FROM staged_batches WHERE batch_id = ?1",
            params![batch_ref.id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if recorded.ok_or_else(not_found)? as usize > MAX_BATCH_GRANT_BYTES {
        return Err(invalid());
    }
    let bytes = read_sealed(tx, batch_ref, v1::StagePurpose::FileGrantPaths, &consumer)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let paths: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    if paths.len() > MAX_BATCH_GRANT_PATHS {
        return Err(invalid());
    }
    Ok(paths)
}

fn path_covers(released: &str, planned: &str) -> bool {
    let (released, planned) = (
        released.trim_end_matches('/'),
        planned.trim_end_matches('/'),
    );
    released == planned
        || planned
            .strip_prefix(released)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Canonical scopes overlap when equal or one is a prefix of the other at a segment boundary; conservative for files too.
pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    path_covers(a, b) || path_covers(b, a)
}

/// Per-path bounds, checked on every inline and batch path before canonicalization or any lock lookup.
const MAX_GRANT_PATH_BYTES: usize = 4096;
const MAX_GRANT_PATH_SEGMENTS: usize = 64;

pub(crate) fn bounded_canonical_path(raw: &str) -> Result<String, crate::error::Rejection> {
    if raw.len() > MAX_GRANT_PATH_BYTES {
        return Err(invalid());
    }
    let path = canonical_scope(raw).ok_or_else(invalid)?;
    if path.trim_end_matches('/').split('/').count() > MAX_GRANT_PATH_SEGMENTS {
        return Err(invalid());
    }
    Ok(path)
}

/// Locks in `repo_id` overlapping any of the canonical `paths`, each lock once.
/// Per path (≤ 64 segments, ≤ 4,096 bytes): one key allocation, ≤ 2 lookups per ancestor (file and
/// `/`-marked directory key) on borrowed prefixes of that key, and one descendant range scan: O((d + k) log N) for N locks and k hits.
pub(crate) fn overlapping_locks_for_paths<'a>(
    state: &'a DaemonState,
    repo_id: &str,
    paths: &BTreeSet<String>,
) -> Vec<&'a v1::FileLock> {
    let locks = state.rows::<v1::FileLock>();
    let mut hits: BTreeMap<&str, &v1::FileLock> = BTreeMap::new();
    let repo_prefix = lock_key(repo_id, "");
    let prefix = repo_prefix.len();
    let mut key = String::new();
    for path in paths {
        let path = path.trim_end_matches('/');
        key.clear();
        key.push_str(&repo_prefix);
        key.push_str(path);
        key.push('/');
        let bare = &key[..key.len() - 1];
        let ancestors = path
            .match_indices('/')
            .map(|(at, _)| prefix + at)
            .chain(std::iter::once(bare.len()))
            .flat_map(|end| [&key[..end], &key[..=end]])
            .filter_map(|ancestor| locks.get_key_value(ancestor));
        for (lock_id, lock) in ancestors {
            if lock.repo_id == repo_id && paths_overlap(path, &lock.canonical_path) {
                hits.insert(lock_id, lock);
            }
        }
        let descendants = locks
            .range::<str, _>((Bound::Included(key.as_str()), Bound::Unbounded))
            .take_while(|(lock_id, _)| lock_id.starts_with(key.as_str()));
        for (lock_id, lock) in descendants {
            if lock.repo_id == repo_id && paths_overlap(path, &lock.canonical_path) {
                hits.insert(lock_id, lock);
            }
        }
    }
    hits.into_values().collect()
}

pub(crate) fn overlapping_locks<'a>(
    state: &'a DaemonState,
    repo_id: &str,
    path: &str,
) -> Vec<&'a v1::FileLock> {
    let mut set = BTreeSet::new();
    set.insert(path.to_owned());
    overlapping_locks_for_paths(state, repo_id, &set)
}

/// Bumps the node's ownership, evidence and structural revisions after a lock-scope change.
fn bump_scope(tx: &mut Tx, lane_id: &str) -> Result<u64, crate::error::Rejection> {
    let mut node = live_node(tx, lane_id)?;
    node.evidence_revision += 1;
    node.structural_revision += 1;
    let version = {
        let mut meta = tx.internal().nodes.entry(lane_id.to_owned()).or_default();
        meta.ownership_version += 1;
        meta.ownership_version
    };
    node.ownership_version = version;
    put_node(tx, node);
    Ok(version)
}

pub(crate) fn grant_files(tx: &mut Tx, request: &v1::GrantFilesRequest) -> Decision {
    let lane_id = node_target(&request.meta)?;
    live_node(tx, &lane_id)?;
    if request.batch_ref.is_some() && !request.paths.is_empty() {
        return Err(invalid());
    }
    if request.repo_id.is_empty() {
        return Err(invalid());
    }
    let (mission_id, lane_repo, current_version) = {
        let meta = tx
            .internal_ref()
            .nodes
            .get(&lane_id)
            .cloned()
            .unwrap_or_default();
        (meta.mission_id, meta.repo_id, meta.ownership_version)
    };
    if lane_repo != request.repo_id {
        return Err(invalid());
    }
    if request.ownership_version != current_version {
        return Err(revision_conflict(current_version).with_winner(tx.make_ref(
            "plan_nodes",
            &lane_id,
            tx.get::<v1::PlanNode>(&lane_id).map_or(0, |n| n.revision),
        )));
    }
    let raw_paths = match &request.batch_ref {
        Some(batch_ref) => batch_paths(tx, request, batch_ref)?,
        None if request.paths.len() > MAX_GRANT_PATHS => return Err(invalid()),
        None => request.paths.clone(),
    };
    if raw_paths.is_empty() {
        return Err(invalid());
    }
    let mut paths = BTreeSet::new();
    for path in &raw_paths {
        paths.insert(bounded_canonical_path(path)?);
    }
    let conflicts: Vec<&v1::FileLock> =
        overlapping_locks_for_paths(tx.state(), &request.repo_id, &paths)
            .into_iter()
            .filter(|lock| lock.holder_lane_id != lane_id)
            .collect();
    if let Some(first) = conflicts.first() {
        return Err(issue(IssueCode::GateBlocked)
            .with_winner(first.r#ref.clone().unwrap_or_default())
            .with_count(conflicts.len() as u64)
            .with_guardrail(
                GuardrailKind::FileLockConflictPrevented,
                &mission_id,
                Some(&lane_id),
            ));
    }
    let new_paths: Vec<String> = paths
        .into_iter()
        .filter(|path| {
            tx.get::<v1::FileLock>(&lock_key(&request.repo_id, path))
                .is_none()
        })
        .collect();
    let grant_id = tx.next_id("grant");
    let grant_ref = tx.make_ref("grants", &grant_id, 1);
    if new_paths.is_empty() {
        return Ok(Accepted::completed(1, Some(grant_ref)));
    }
    let lane = live_node(tx, &lane_id)?;
    crate::design::gate::check_design_gate_for_grant(
        tx,
        &lane,
        &new_paths,
        lane.structural_revision + 1,
    )?;
    let version = bump_scope(tx, &lane_id)?;
    for path in new_paths {
        let key = lock_key(&request.repo_id, &path);
        let lock = v1::FileLock {
            r#ref: Some(tx.make_ref("file_locks", &key, 1)),
            repo_id: request.repo_id.clone(),
            canonical_path: path,
            holder_lane_id: lane_id.clone(),
            ownership_version: version,
            grant_ref: Some(grant_ref.clone()),
            acquired_at: Some(ts(tx.now)),
        };
        tx.put(lock);
    }
    Ok(Accepted::completed(1, Some(grant_ref)))
}

pub(super) fn unsettled_claims(
    sql: &rusqlite::Connection,
    node_ids: &[String],
) -> Result<u64, crate::error::Rejection> {
    let mut count = 0u64;
    for node_id in node_ids {
        let found: i64 = sql
            .query_row(
                "SELECT COUNT(*) FROM effect_ledger WHERE target_kind = 'plan_nodes' AND target_id = ?1 AND state = 'claimed'",
                params![node_id],
                |row| row.get(0),
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        count += found as u64;
    }
    Ok(count)
}

fn node_repo_id<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a str> {
    state
        .internal
        .node_specs
        .get(node_id)
        .map(|s| s.repo_id.as_str())
        .filter(|r| !r.is_empty())
        .or_else(|| {
            state
                .internal
                .nodes
                .get(node_id)
                .map(|m| m.repo_id.as_str())
                .filter(|r| !r.is_empty())
        })
}

/// Returns `(repo_id, unreleased_planned_paths)` for a live non-done node, or `None` when done or empty.
pub(crate) fn unreleased_planned_paths(
    state: &DaemonState,
    node_id: &str,
) -> Option<(String, Vec<String>)> {
    if state.internal.nodes.get(node_id).is_none_or(|m| m.done) {
        return None;
    }
    let spec = state.internal.node_specs.get(node_id)?;
    let repo_id = node_repo_id(state, node_id)?;
    let paths: Vec<String> = spec
        .planned_owned_files
        .iter()
        .filter(|p| !spec.released_files.contains(p.as_str()))
        .cloned()
        .collect();
    if paths.is_empty() {
        return None;
    }
    Some((repo_id.to_owned(), paths))
}

/// Whether `(repo_id, path)` has no overlapping active lock or earlier reserved planned path.
pub(crate) fn path_available_for_lock(
    state: &DaemonState,
    reserved_paths: &[(String, String)],
    repo_id: &str,
    path: &str,
) -> bool {
    !reserved_paths
        .iter()
        .any(|(r, p)| r == repo_id && paths_overlap(p, path))
        && overlapping_locks(state, repo_id, path).is_empty()
}

fn prereq_blocks_path(state: &DaemonState, prereq_id: &str, repo_id: &str, path: &str) -> bool {
    if state.internal.nodes.get(prereq_id).is_none_or(|m| m.done) {
        return false;
    }
    if state
        .tables
        .file_locks
        .lock_keys_for_holder(prereq_id)
        .filter_map(|lk| state.tables.file_locks.get(lk))
        .any(|lock| lock.repo_id == repo_id && paths_overlap(&lock.canonical_path, path))
    {
        return true;
    }
    unreleased_planned_paths(state, prereq_id)
        .is_some_and(|(r, paths)| r == repo_id && paths.iter().any(|p| paths_overlap(p, path)))
}

/// Acquires deferred planned `FileLock`s for live non-done nodes in `mission_id` in deterministic topological order.
pub(crate) fn handoff_planned_locks(tx: &mut Tx, mission_id: &str) {
    let live_ids: Vec<String> = tx
        .internal_ref()
        .nodes
        .node_ids_for_mission(mission_id)
        .filter(|id| tx.get::<v1::PlanNode>(id).is_some())
        .map(str::to_owned)
        .collect();
    if live_ids.is_empty() {
        return;
    }
    let idx_by_id: BTreeMap<&str, usize> = live_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let n = live_ids.len();
    let mut indegree = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut prereqs_by_node: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut seen_edges: BTreeSet<&str> = BTreeSet::new();
    for id in &live_ids {
        for ek in tx.state().tables.edges.incident_edge_ids(id) {
            if !seen_edges.insert(ek) {
                continue;
            }
            let Some(edge) = tx.state().tables.edges.get(ek) else {
                continue;
            };
            if let Some(&to) = idx_by_id.get(edge.dependent_id.as_str()) {
                prereqs_by_node[to].push(edge.prerequisite_id.clone());
                if let Some(&from) = idx_by_id.get(edge.prerequisite_id.as_str()) {
                    adj[from].push(to);
                    indegree[to] += 1;
                }
            }
        }
    }
    let mut ready: BTreeSet<(&str, usize)> = (0..n)
        .filter(|&i| indegree[i] == 0)
        .map(|i| (live_ids[i].as_str(), i))
        .collect();
    let mut ordered = Vec::with_capacity(n);
    while let Some((_, u)) = ready.pop_first() {
        ordered.push(u);
        for &v in &adj[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.insert((live_ids[v].as_str(), v));
            }
        }
    }
    for (i, &deg) in indegree.iter().enumerate() {
        if deg > 0 {
            ordered.push(i);
        }
    }

    let mut visited = vec![false; n];
    let mut reserved_paths: Vec<(String, String)> = Vec::new();
    for node_idx in ordered {
        visited[node_idx] = true;
        let node_id = &live_ids[node_idx];
        let Some((repo_id, unreleased)) = unreleased_planned_paths(tx.state(), node_id) else {
            continue;
        };
        let prereqs = &prereqs_by_node[node_idx];
        let mut to_acquire: Vec<String> = Vec::new();
        for path in unreleased {
            if tx
                .get::<v1::FileLock>(&lock_key(&repo_id, &path))
                .is_some_and(|l| l.holder_lane_id == *node_id)
            {
                reserved_paths.push((repo_id.clone(), path));
                continue;
            }
            let blocked_by_unvisited_prereq = prereqs.iter().any(|prereq_id| {
                let already_visited = idx_by_id
                    .get(prereq_id.as_str())
                    .is_some_and(|&from| visited[from]);
                !already_visited && prereq_blocks_path(tx.state(), prereq_id, &repo_id, &path)
            });
            if !blocked_by_unvisited_prereq
                && path_available_for_lock(tx.state(), &reserved_paths, &repo_id, &path)
            {
                to_acquire.push(path.clone());
            }
            reserved_paths.push((repo_id.clone(), path));
        }
        if to_acquire.is_empty() {
            continue;
        }
        let before = hooks::scope_stamp(tx.state(), node_id);
        let Ok(version) = bump_scope(tx, node_id) else {
            continue;
        };
        hooks::carry_attestation(tx, node_id, before);
        let grant_ref = tx.make_ref("grants", &format!("commit-dag-{node_id}"), version);
        for path in to_acquire {
            let key = lock_key(&repo_id, &path);
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", &key, 1)),
                repo_id: repo_id.clone(),
                canonical_path: path,
                holder_lane_id: node_id.clone(),
                ownership_version: version,
                grant_ref: Some(grant_ref.clone()),
                acquired_at: Some(ts(tx.now)),
            });
        }
    }
}

/// Removes `locks`, marks released and covered planned paths on each holder, and runs topological handoff per affected mission.
pub(crate) fn release_locks_and_handoff(
    tx: &mut Tx,
    locks: &[(String, String, String)],
) -> Result<(), crate::error::Rejection> {
    let mut affected_missions = BTreeSet::new();
    for (key, holder, path) in locks {
        tx.remove::<v1::FileLock>(key);
        if let Some(spec) = tx.internal().node_specs.get_mut(holder) {
            spec.released_files.insert(path.clone());
            let covered: Vec<String> = spec
                .planned_owned_files
                .iter()
                .filter(|planned| path_covers(path, planned))
                .cloned()
                .collect();
            spec.released_files.extend(covered);
        }
        if let Some(mission_id) = tx
            .internal_ref()
            .nodes
            .get(holder)
            .map(|m| m.mission_id.as_str())
            .filter(|m| !m.is_empty())
        {
            affected_missions.insert(mission_id.to_owned());
        }
    }
    for mission_id in affected_missions {
        handoff_planned_locks(tx, &mission_id);
    }
    Ok(())
}

/// Frees every lock of the grant; a non-zero `ownership_version` must be the newest among them, so an added path is never freed unseen.
pub(crate) fn release_files(tx: &mut Tx, request: &v1::ReleaseFilesRequest) -> Decision {
    let grant = request.grant_ref.clone().ok_or_else(invalid)?;
    let held: Vec<(String, String, String)> = tx
        .rows::<v1::FileLock>()
        .iter()
        .filter(|(_, lock)| lock.grant_ref.as_ref().is_some_and(|g| g.id == grant.id))
        .map(|(key, lock)| {
            (
                key.clone(),
                lock.holder_lane_id.clone(),
                lock.canonical_path.clone(),
            )
        })
        .collect();
    let Some((_, lane, _)) = held.first().cloned() else {
        return Err(not_found());
    };
    let current = held
        .iter()
        .filter_map(|(key, _, _)| tx.get::<v1::FileLock>(key))
        .map(|lock| lock.ownership_version)
        .max()
        .unwrap_or(0);
    if request.ownership_version != 0 && request.ownership_version != current {
        return Err(revision_conflict(current));
    }
    if unsettled_claims(tx.sql, std::slice::from_ref(&lane))? > 0 {
        return Err(issue(IssueCode::GateBlocked));
    }
    bump_scope(tx, &lane)?;
    release_locks_and_handoff(tx, &held)?;
    Ok(Accepted::completed(grant.revision + 1, Some(grant)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};
    use crate::state::NodeMeta;
    use std::sync::Arc;

    fn grant_request(lane: &str) -> v1::GrantFilesRequest {
        v1::GrantFilesRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.into(),
                    node_id: Some(lane.into()),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: String::new(),
            }),
            repo_id: "atlas-app".into(),
            ownership_version: 0,
            paths: vec!["src/held.rs".into()],
            batch_ref: None,
        }
    }

    #[tokio::test]
    async fn conflicting_grant_rejection_carries_the_file_lock_guardrail() {
        let dir = std::env::temp_dir().join(format!("akort-grants-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = crate::AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let rejection = daemon
            .host(|tx| {
                for lane in ["guard-a", "guard-b"] {
                    tx.internal().nodes.insert(
                        lane.into(),
                        NodeMeta {
                            mission_id: ids::MISSION_LIVE.into(),
                            repo_id: "atlas-app".into(),
                            ..Default::default()
                        },
                    );
                    tx.put(v1::PlanNode {
                        id: lane.into(),
                        revision: 1,
                        ..Default::default()
                    });
                }
                grant_files(tx, &grant_request("guard-a")).expect("first grant");
                Ok(grant_files(tx, &grant_request("guard-b")).expect_err("conflict"))
            })
            .await
            .expect("host")
            .expect("decide");
        assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
        let guardrail = rejection.guardrail.expect("guardrail");
        assert_eq!(guardrail.kind, GuardrailKind::FileLockConflictPrevented);
        assert_eq!(guardrail.mission_id, ids::MISSION_LIVE);
        assert_eq!(guardrail.plan_node_id.as_deref(), Some("guard-b"));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const LANE: &str = "lane-a";
    const GRANT: &str = "commit-dag-lane-a";

    fn run<R>(
        state: &mut DaemonState,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
    ) -> Result<R, crate::error::Rejection> {
        crate::storage::run_detached(state, "env", at(10, 50), decide).expect("ledger")
    }

    /// One grant whose second path a handoff added at version 3.
    fn handed_off() -> DaemonState {
        let mut state = DaemonState::default();
        run(&mut state, |tx| {
            tx.internal().nodes.insert(
                LANE.into(),
                NodeMeta {
                    ownership_version: 3,
                    ..Default::default()
                },
            );
            tx.put(v1::PlanNode {
                id: LANE.into(),
                ownership_version: 3,
                ..Default::default()
            });
            for (path, version) in [("src/seen.rs", 2), ("src/added.rs", 3)] {
                let key = lock_key("repo", path);
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &key, 1)),
                    repo_id: "repo".into(),
                    canonical_path: path.into(),
                    holder_lane_id: LANE.into(),
                    ownership_version: version,
                    grant_ref: Some(tx.make_ref("grants", GRANT, version)),
                    acquired_at: None,
                });
            }
            Ok(())
        })
        .expect("seed");
        state
    }

    fn release(
        state: &mut DaemonState,
        ownership_version: u64,
    ) -> Result<(), crate::error::Rejection> {
        run(state, |tx| {
            let request = v1::ReleaseFilesRequest {
                grant_ref: Some(tx.make_ref("grants", GRANT, 2)),
                ownership_version,
                ..Default::default()
            };
            release_files(tx, &request).map(|_| ())
        })
    }

    #[test]
    fn release_at_another_version_than_the_newest_lock_refuses_and_frees_nothing() {
        for stale in [2, 4] {
            let mut state = handed_off();
            let node = state.get::<v1::PlanNode>(LANE).cloned();
            let refused = release(&mut state, stale).expect_err("refused");
            assert_eq!(refused.code(), Some(IssueCode::RevisionConflict));
            assert_eq!(refused.issue().current_revision, Some(3));
            assert_eq!(state.rows::<v1::FileLock>().len(), 2);
            assert_eq!(state.get::<v1::PlanNode>(LANE).cloned(), node);
        }
    }

    #[test]
    fn release_at_the_newest_version_or_unchecked_frees_the_whole_grant() {
        for version in [3, 0] {
            let mut state = handed_off();
            release(&mut state, version).expect("released");
            assert!(state.rows::<v1::FileLock>().is_empty(), "{version}");
        }
    }
}
