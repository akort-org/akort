//! File-ownership grants: exclusive path locks per lane and their release.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::{MAX_GRANT_PATHS, canonical_scope, live_node, lock_key, node_target, put_node, target};
use crate::clock::ts;
use crate::error::{GuardrailKind, invalid, issue, not_found, revision_conflict};
use crate::staging::read_sealed;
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

/// Canonical scopes overlap when equal or one is a prefix of the other at a segment boundary; conservative for files too.
pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    let nested = |outer: &str, inner: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    a == b || nested(a, b) || nested(b, a)
}

/// Per-path bounds, checked on every inline and batch path before canonicalization or any lock lookup.
const MAX_GRANT_PATH_BYTES: usize = 4096;
const MAX_GRANT_PATH_SEGMENTS: usize = 64;

fn bounded_canonical_path(raw: &str) -> Result<String, crate::error::Rejection> {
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
fn overlapping_locks<'a>(
    tx: &'a Tx,
    repo_id: &str,
    paths: &BTreeSet<String>,
) -> Vec<&'a v1::FileLock> {
    let locks = tx.rows::<v1::FileLock>();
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
    let conflicts: Vec<&v1::FileLock> = overlapping_locks(tx, &request.repo_id, &paths)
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

pub(crate) fn release_files(tx: &mut Tx, request: &v1::ReleaseFilesRequest) -> Decision {
    let grant = request.grant_ref.clone().ok_or_else(invalid)?;
    let held: Vec<(String, String)> = tx
        .rows::<v1::FileLock>()
        .iter()
        .filter(|(_, lock)| lock.grant_ref.as_ref().is_some_and(|g| g.id == grant.id))
        .map(|(key, lock)| (key.clone(), lock.holder_lane_id.clone()))
        .collect();
    let Some((_, lane)) = held.first().cloned() else {
        return Err(not_found());
    };
    if unsettled_claims(tx.sql, std::slice::from_ref(&lane))? > 0 {
        return Err(issue(IssueCode::GateBlocked));
    }
    for (key, _) in held {
        tx.remove::<v1::FileLock>(&key);
    }
    bump_scope(tx, &lane)?;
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
}
