// SPDX-License-Identifier: AGPL-3.0-only
//! The `DesignGate` admission check shared by `RunReady`, `AdoptAgent` and MCP `Implement`.

use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};
use rusqlite::{OptionalExtension, params};
use sha2::Digest;

use crate::authz::ActorKind;
use crate::daemon::Actor;
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::state::{DaemonState, DesignBinding, DesignDecision, NodeMeta};
use crate::storage::Tx;

/// Paths whose change needs an approved design. Repo-relative; `**` spans directories, `*` one segment.
pub const UI_GLOBS: &[&str] = &[
    "**/*.tsx",
    "**/*.jsx",
    "**/*.vue",
    "**/*.svelte",
    "**/*.css",
    "**/*.scss",
    "**/*.html",
    "**/*.akort.design.json",
    "**/ui/**",
    "**/components/**",
];

const MAX_WAIVER_REASON_BYTES: usize = 1024;

pub enum DesignSource<'a> {
    /// A repo-relative `*.akort.design.json`.
    Path(&'a str),
    /// A user-integrated reference such as a `.fig` file.
    External(&'a str),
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

/// A write-scope entry counts as UI when it matches a UI glob or may be a directory a UI glob matches beneath.
pub fn scope_may_contain_ui(path: &str) -> bool {
    is_ui_path(path) || !file_like(path)
}

/// Every UI glob starts with `**`, so only a path whose last segment carries an extension is known not to hold one.
fn file_like(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|name| name.rfind('.'))
        .is_some_and(|dot| dot > 0)
}

/// The node's effective write scope: its locks, its owner's declared files and `extra_paths`.
fn in_ui_scope(state: &DaemonState, node: &v1::PlanNode, extra_paths: &[String]) -> bool {
    let declared = state
        .internal
        .agents
        .get(&node.owner)
        .map(|meta| meta.owned_files.as_slice())
        .unwrap_or_default();
    extra_paths
        .iter()
        .chain(declared)
        .any(|path| scope_may_contain_ui(path))
        || state.rows::<v1::FileLock>().values().any(|lock| {
            lock.holder_lane_id == node.id && scope_may_contain_ui(&lock.canonical_path)
        })
}

fn binding_open(binding: &DesignBinding, node: &v1::PlanNode) -> bool {
    binding.node_revision == node.structural_revision
        && match binding.decision {
            DesignDecision::Approved => binding.content_digest.is_some(),
            DesignDecision::Waived => true,
            DesignDecision::Pending | DesignDecision::Revise => false,
        }
}

fn is_hotfix(node: &v1::PlanNode) -> bool {
    node.kind == Some(PlanNodeKind::Hotfix as i32)
}

/// The gate verdict from state alone; `extra_paths` adds paths beyond the node's own locks (adopt's dirty files).
pub fn design_gate_open(state: &DaemonState, node: &v1::PlanNode, extra_paths: &[String]) -> bool {
    if is_hotfix(node) {
        return true;
    }
    bound(state, &node.id).is_some_and(|binding| binding_open(binding, node))
        || !in_ui_scope(state, node, extra_paths)
}

/// Gates scope added to a RUNNING lane (`GrantFiles`), checked against the pre-grant node before its revision bumps.
pub fn check_scope_expansion(
    tx: &Tx,
    node: &v1::PlanNode,
    new_paths: &[String],
) -> Result<(), Rejection> {
    let running = tx
        .internal_ref()
        .nodes
        .get(&node.id)
        .is_some_and(|meta| meta.running);
    if running {
        check_design_gate(tx, node, new_paths)
    } else {
        Ok(())
    }
}

fn bound<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a DesignBinding> {
    state
        .internal
        .node_design_adoption
        .get(node_id)
        .and_then(|entry| entry.design_bound.as_ref())
}

/// Admission check for every way into implementation; confirms the mirror against SQL and fails closed.
pub fn check_design_gate(
    tx: &Tx,
    node: &v1::PlanNode,
    extra_paths: &[String],
) -> Result<(), Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    if !design_gate_open(tx.state(), node, extra_paths) {
        return Err(blocked());
    }
    if is_hotfix(node) {
        return Ok(());
    }
    let Some(meta) = tx.internal_ref().nodes.get(&node.id) else {
        return Err(blocked());
    };
    let Some(binding) = bound(tx.state(), &node.id) else {
        return Ok(());
    };
    let row: Option<(i64, String, Option<String>)> = tx
        .sql
        .query_row(
            "SELECT revision, gate_state, content_digest FROM design_approvals
             WHERE plan_id = ?1 AND node_id = ?2 ORDER BY revision DESC LIMIT 1",
            params![meta.mission_id, node.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_failed)?;
    let confirmed = row.is_some_and(|(revision, state, digest)| {
        u64::try_from(revision).ok() == Some(binding.revision)
            && state == gate_state(binding.decision)
            && digest == binding.content_digest
    });
    if confirmed { Ok(()) } else { Err(blocked()) }
}

fn sql_failed(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

fn sql_revision(revision: u64) -> Result<i64, Rejection> {
    i64::try_from(revision).map_err(|_| invalid())
}

fn gate_state(decision: DesignDecision) -> &'static str {
    match decision {
        DesignDecision::Pending => "pending",
        DesignDecision::Approved => "approved",
        DesignDecision::Revise => "revise",
        DesignDecision::Waived => "waived",
    }
}

fn require_owner(decider: &Actor) -> Result<(), Rejection> {
    if decider.kind == ActorKind::Owner {
        Ok(())
    } else {
        Err(issue(IssueCode::PermissionDenied))
    }
}

fn node_meta(tx: &Tx, node_id: &str) -> Result<(v1::PlanNode, NodeMeta), Rejection> {
    let node = tx
        .get::<v1::PlanNode>(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    let meta = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    Ok((node, meta))
}

fn next_revision(tx: &Tx, mission_id: &str, node_id: &str) -> Result<u64, Rejection> {
    let latest: Option<i64> = tx
        .sql
        .query_row(
            "SELECT MAX(revision) FROM design_approvals WHERE plan_id = ?1 AND node_id = ?2",
            params![mission_id, node_id],
            |row| row.get(0),
        )
        .map_err(sql_failed)?;
    u64::try_from(latest.unwrap_or(0))
        .map(|latest| latest + 1)
        .map_err(|_| issue(IssueCode::Unsupported))
}

fn bind(tx: &mut Tx, node_id: &str, binding: DesignBinding) {
    tx.internal()
        .node_design_adoption
        .entry(node_id.to_owned())
        .or_default()
        .design_bound = Some(binding);
}

/// Records a new pending design revision for `node_id`; returns its revision.
pub fn attach_design(
    tx: &mut Tx,
    node_id: &str,
    source: DesignSource<'_>,
    content_digest: &str,
) -> Result<u64, Rejection> {
    let (node, meta) = node_meta(tx, node_id)?;
    akort_proto::validate_sha256("content_digest", content_digest).map_err(|_| invalid())?;
    let (kind, reference) = match source {
        DesignSource::Path(path) if path.ends_with(".akort.design.json") => ("akort_design", path),
        DesignSource::Path(_) => return Err(invalid()),
        DesignSource::External(reference) if !reference.is_empty() => ("external_fig", reference),
        DesignSource::External(_) => return Err(invalid()),
    };
    let revision = next_revision(tx, &meta.mission_id, node_id)?;
    tx.sql
        .execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![
                meta.mission_id,
                node_id,
                sql_revision(revision)?,
                kind,
                reference,
                content_digest,
                tx.now.timestamp_millis()
            ],
        )
        .map_err(sql_failed)?;
    bind(
        tx,
        node_id,
        DesignBinding {
            revision,
            content_digest: Some(content_digest.to_owned()),
            decision: DesignDecision::Pending,
            node_revision: node.structural_revision,
        },
    );
    Ok(revision)
}

/// The node's structural revision as the owner reviewed it; a decision on any other revision conflicts.
fn require_reviewed_revision(node: &v1::PlanNode, reviewed: u64) -> Result<(), Rejection> {
    if node.structural_revision == reviewed {
        Ok(())
    } else {
        Err(revision_conflict(node.structural_revision))
    }
}

fn decide(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    review: Option<(&str, u64)>,
    decision: DesignDecision,
) -> Result<(), Rejection> {
    require_owner(decider)?;
    let (node, meta) = node_meta(tx, node_id)?;
    let Some(binding) = bound(tx.state(), node_id).cloned() else {
        return Err(not_found());
    };
    if let Some((_, reviewed)) = review {
        require_reviewed_revision(&node, reviewed)?;
        if binding.node_revision != reviewed {
            return Err(revision_conflict(node.structural_revision));
        }
    }
    let digest_matches =
        review.is_none_or(|(digest, _)| binding.content_digest.as_deref() == Some(digest));
    if binding.revision != revision
        || binding.decision != DesignDecision::Pending
        || !digest_matches
    {
        return Err(revision_conflict(binding.revision));
    }
    let updated = tx
        .sql
        .execute(
            "UPDATE design_approvals SET gate_state = ?1, approver = ?2, decided_at_ms = ?3
             WHERE plan_id = ?4 AND node_id = ?5 AND revision = ?6 AND gate_state = 'pending'",
            params![
                gate_state(decision),
                decider.principal,
                tx.now.timestamp_millis(),
                meta.mission_id,
                node_id,
                sql_revision(revision)?
            ],
        )
        .map_err(sql_failed)?;
    if updated != 1 {
        return Err(revision_conflict(binding.revision));
    }
    bind(
        tx,
        node_id,
        DesignBinding {
            decision,
            ..binding
        },
    );
    Ok(())
}

/// Owner **Approve Design** of `(revision, content_digest)` as reviewed at node structural revision `reviewed_node_revision`.
pub fn approve_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    content_digest: &str,
    reviewed_node_revision: u64,
) -> Result<(), Rejection> {
    decide(
        tx,
        decider,
        node_id,
        revision,
        Some((content_digest, reviewed_node_revision)),
        DesignDecision::Approved,
    )
}

/// Owner **Revise**: the latest revision is rejected; its feedback is never stored.
pub fn revise_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
) -> Result<(), Rejection> {
    decide(tx, decider, node_id, revision, None, DesignDecision::Revise)
}

/// Owner-only skip waiver of the node as reviewed at `reviewed_node_revision`; stores a digest of `reason`, never its text (F200).
pub fn waive_design_gate(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    reviewed_node_revision: u64,
    reason: &str,
) -> Result<u64, Rejection> {
    require_owner(decider)?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > MAX_WAIVER_REASON_BYTES {
        return Err(invalid());
    }
    let (node, meta) = node_meta(tx, node_id)?;
    require_reviewed_revision(&node, reviewed_node_revision)?;
    let revision = next_revision(tx, &meta.mission_id, node_id)?;
    let now = tx.now.timestamp_millis();
    tx.sql
        .execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES (?1, ?2, ?3, 'waived', ?4, ?5, ?6, ?5)",
            params![
                meta.mission_id,
                node_id,
                sql_revision(revision)?,
                decider.principal,
                now,
                reason_digest(reason)
            ],
        )
        .map_err(sql_failed)?;
    bind(
        tx,
        node_id,
        DesignBinding {
            revision,
            content_digest: None,
            decision: DesignDecision::Waived,
            node_revision: node.structural_revision,
        },
    );
    Ok(revision)
}

fn reason_digest(reason: &str) -> String {
    format!(
        "sha256:{}",
        hex::encode(sha2::Sha256::digest(reason.as_bytes()))
    )
}
